use anyhow::{Context, Result};
use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use chrono::{DateTime, Utc};
use teloxide::dispatching::dialogue::InMemStorage;
use teloxide::macros::BotCommands;
use teloxide::net::Download;
use teloxide::prelude::*;
use teloxide::types::{
    InlineKeyboardButton, InlineKeyboardMarkup, InputFile, InputMedia, InputMediaPhoto, MessageId,
    ParseMode,
};
use teloxide::{Bot, RequestError};

use super::html_ui::media_pending::{
    Outcome as VideoOutcome, Receipt as VideoReceipt, Target as VideoTarget, UploadUncertain,
};
use super::html_ui::{DeliveryContext, DeliveryResult};
use super::models::View;
use crate::bot::router::{
    router, AdminPayload, CameraPayload, CommandPayload, ControlPayload, DeviceCmd, Payload,
    RecordingRuleEditField,
};
use crate::bot::State;
use crate::core::camera_recording::ArchiveReadLease;
use crate::core::cameras::VideoSource;
use crate::core::commands::{CommandExecution, CommandSource};
use crate::db;
use crate::models::UiMessageMode;
use crate::models::{AppConfig, DialogueAdmission, FormAnchor};

pub type MyDialogue = Dialogue<State, InMemStorage<State>>;

const TELEGRAM_STANDARD_UPLOAD_LIMIT_BYTES: u64 = 50_000_000;
const TELEGRAM_MIN_COMPRESSED_VIDEO_BYTES: u64 = 500_000;
const TELEGRAM_PHOTO_CAPTION_LIMIT_CHARS: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditViewResult {
    Updated(UiMessageMode),
    UnchangedAtTelegram(UiMessageMode),
    NotModified,
    ReplacedHtml(MessageId),
    MessageMissing,
    ModeChanged,
    ClassicFallback,
}

#[derive(Clone, Copy)]
pub(super) enum NewViewMode {
    Preferred,
    ClassicFallback,
}

impl EditViewResult {
    fn replacement_mode(self) -> NewViewMode {
        if self == Self::ClassicFallback {
            NewViewMode::ClassicFallback
        } else {
            NewViewMode::Preferred
        }
    }
}

#[derive(BotCommands, Clone, Debug)]
#[command(rename_rule = "lowercase", description = "Доступные команды:")]
pub enum Command {
    #[command(description = "Показать главное меню")]
    Start,
    #[command(description = "Помощь / Help")]
    Help,
    #[command(description = "Отменить ввод / Cancel input")]
    Cancel,
    #[command(description = "Выбрать вид интерфейса / Interface")]
    Ui,
    #[command(description = "Кнопки Telegram / Classic interface")]
    Classic,
    #[command(description = "HTML-интерфейс / HTML interface")]
    Html,
}

/// Точка входа для команд. Соответствует Google Standard по очистке ресурсов.
pub async fn handle_command(
    bot: Bot,
    msg: Message,
    cmd: Command,
    config: Arc<AppConfig>,
    dialogue: MyDialogue,
) -> Result<()> {
    let user_id = msg.from.as_ref().context("User missing")?.id.0;
    let chat_id = msg.chat.id;
    let form_transition = config.begin_form_transition(user_id, None, false);
    let update = TrackedViewUpdate::new(&config, user_id, form_transition);
    let token = &update.token;
    let cancelled_state = if matches!(cmd, Command::Cancel) {
        let generation = config
            .dialogue_generations
            .get(&user_id)
            .filter(|admission| db::user::request_admission_matches(user_id, &admission.generation))
            .map(|admission| admission.generation.clone());
        let form = generation
            .as_deref()
            .map(|generation| FormDelivery::capture(&config, user_id, generation, None));
        // Resolve the review visible when cancellation began, including a
        // classic continuation page.
        let visible = current_input_payload(&config, user_id).await;
        let state = if let Some(form) = form {
            let Some(state) = form.cancel_input(&dialogue).await? else {
                return Ok(());
            };
            state
        } else {
            State::Idle
        };
        if let Some(Payload::Command(CommandPayload::Result { id })) =
            visible?.map(|payload| payload.for_refresh())
        {
            if let Some(generation) = db::admission_generation(user_id, &config.db).await? {
                db::pending_commands::cancel_active_review(id, user_id, &generation, &config.db)
                    .await?;
            }
        }
        state
    } else if matches!(cmd, Command::Classic | Command::Html) {
        dialogue.get().await?.unwrap_or_default()
    } else {
        State::Idle
    };

    log::info!("Processing command {:?} for user {}", cmd, user_id);

    let view = match cmd {
        Command::Ui | Command::Classic | Command::Html => {
            let mut payload = Payload::Personal(super::personal::PersonalPayload::Interface);
            let unavailable = matches!(cmd, Command::Html) && !config.html_ui.available();
            if !matches!(cmd, Command::Ui) && !unavailable {
                let mode = if matches!(cmd, Command::Html) {
                    db::interface::InterfaceMode::Html
                } else {
                    db::interface::InterfaceMode::Classic
                };
                db::interface::set(user_id, mode, &config.db).await?;
                config.html_ui.retry_delivery(user_id);
                payload = if matches!(cancelled_state, State::Idle) {
                    mode_switch_payload(
                        config
                            .sessions
                            .get(&user_id)
                            .and_then(|s| Payload::from_string(&s.current_context).ok())
                            .unwrap_or(Payload::Home),
                    )
                } else {
                    input_back_payload(&cancelled_state, user_id, &config).await?
                };
            }
            let mut view = router(payload, user_id, config.clone()).await?;
            view.next_state = None;
            if unavailable {
                view.alert = Some(
                    super::personal::words(
                        view.lang,
                        "HTML-интерфейс недоступен. Сейчас используются кнопки Telegram.",
                        "The HTML interface is unavailable. Telegram buttons are active.",
                    )
                    .into(),
                );
            }
            view
        }
        Command::Help => router(Payload::Help, user_id, config.clone()).await?,
        Command::Cancel => {
            let payload = cancel_input_payload(&cancelled_state, user_id, &config).await?;
            if let Some(generation) = db::admission_generation(user_id, &config.db).await? {
                db::command_choices::cancel_all(user_id, &generation, &config.db).await?;
            }
            let mut view = router(payload, user_id, config.clone()).await?;
            view.next_state = None;
            view
        }
        Command::Start => {
            if let Some(generation) = db::admission_generation(user_id, &config.db).await? {
                db::command_choices::cancel_all(user_id, &generation, &config.db).await?;
            }
            {
                let ui_lock = config.ui_lock_for(user_id);
                let _guard = tokio::select! {
                    biased;
                    _ = token.cancelled() => return Ok(()),
                    guard = ui_lock.lock() => guard,
                };
                let generation = db::admission_generation(user_id, &config.db).await?;
                let anchor = config
                    .sessions
                    .get(&user_id)
                    .filter(|s| s.last_menu_id > 0)
                    .map(|s| (MessageId(s.last_menu_id), s.current_context.clone()));
                if let (Some(generation), Some((message, context))) = (generation, anchor) {
                    let form = FormDelivery::capture(&config, user_id, &generation, Some(message));
                    if token.is_cancelled() {
                        return Ok(());
                    }
                    // Finish observing an issued delete even if newer navigation takes over.
                    let deleted = bot.delete_message(chat_id, message).await;
                    // A lost response can leave the old menu gone as well.
                    if deleted
                        .as_ref()
                        .err()
                        .is_none_or(telegram_may_have_changed_view)
                    {
                        form.invalidate().await;
                        retire_deleted_menu(&config, user_id, message, &context, &generation).await;
                    }
                }
            }

            if token.is_cancelled() {
                return Ok(());
            }
            router(Payload::Home, user_id, config.clone()).await?
        }
    };
    let message = if matches!(cmd, Command::Start) {
        None
    } else {
        config
            .sessions
            .get(&user_id)
            .filter(|s| s.last_menu_id > 0)
            .map(|s| MessageId(s.last_menu_id))
    };
    if let Some(message) = message {
        update_view_cancellable(&bot, chat_id, message, user_id, view, config, Some(token)).await?;
    } else {
        send_new_view_cancellable(&bot, chat_id, user_id, view, config, Some(token)).await?;
    }
    drop(update);

    let _ = bot.delete_message(chat_id, msg.id).await;
    Ok(())
}

// The caller holds the user's UI lock through the delete and this retirement.
async fn retire_deleted_menu(
    config: &AppConfig,
    user_id: u64,
    message: MessageId,
    context: &str,
    generation: &str,
) {
    let _lifecycle = config.admission_lifecycle.lock().await;
    match db::user::admission_is_current(user_id, generation, &config.db).await {
        Ok(true) => {}
        Ok(false) => return,
        Err(error) => {
            log::warn!("Could not recheck deleted menu admission for user {user_id}: {error}");
            if !config
                .dialogue_generations
                .get(&user_id)
                .is_some_and(|admission| admission.generation == generation)
            {
                return;
            }
        }
    }
    {
        let Some(mut session) = config.sessions.get_mut(&user_id) else {
            return;
        };
        if session.last_menu_id != message.0 || session.current_context != context {
            return;
        }
        session.last_menu_id = -1;
        session.current_context.clear();
        session.ui_message_mode = UiMessageMode::Unknown;
    }
    config.html_ui.clear_menu(user_id, message.0, generation);
    if let Err(error) =
        db::user::retire_menu(user_id, message.0, context, generation, &config.db).await
    {
        log::warn!("Could not persist deleted menu retirement for user {user_id}: {error}");
    }
}

fn mode_switch_payload(payload: Payload) -> Payload {
    match payload.for_refresh() {
        // The draft belongs to the previous widget. Restore only the applied range.
        Payload::Control(ControlPayload::QuickAction {
            room,
            device,
            cmd: DeviceCmd::OpenChartRange | DeviceCmd::EditChartRange { .. },
        }) => Payload::Control(ControlPayload::DeviceControl { room, device }),
        payload => payload,
    }
}

pub async fn handle_idle_text(bot: Bot, msg: Message, config: Arc<AppConfig>) -> Result<()> {
    handle_text_command_message(bot, msg, config).await
}

pub async fn handle_text_command_message(
    bot: Bot,
    msg: Message,
    config: Arc<AppConfig>,
) -> Result<()> {
    let Some(user) = msg.from.as_ref() else {
        return Ok(());
    };
    let text = msg.text().unwrap_or("").trim();
    if text.is_empty() {
        return Ok(());
    }
    config.cancel_view_update(user.id.0);
    match handle_text_command(&bot, msg.chat.id, user.id.0, text, config.clone()).await {
        Ok(true) => {
            let _ = bot.delete_message(msg.chat.id, msg.id).await;
        }
        Ok(false) => send_command_help(&bot, msg.chat.id, user.id.0, &config, None).await?,
        Err(error) => {
            // User input and transport details can contain credentials; do not persist them.
            let message = if error.to_string().contains("not found")
                || error.to_string().contains("не найден")
            {
                Some("Target not found. Choose a device / Цель не найдена. Выберите устройство.")
            } else {
                Some("Command could not be completed. Check states / Не удалось выполнить команду. Проверьте состояния.")
            };
            send_command_help(&bot, msg.chat.id, user.id.0, &config, message).await?;
        }
    }
    Ok(())
}

async fn send_command_help(
    bot: &Bot,
    chat: ChatId,
    user: u64,
    config: &Arc<AppConfig>,
    notice: Option<&str>,
) -> Result<()> {
    let lang = db::get_user_language(user, &config.db)
        .await?
        .unwrap_or(config.default_language);
    let en = lang == crate::i18n::Language::En;
    let text = notice.unwrap_or(if en {
        "I did not understand the command. For example: turn on kitchen light or snapshot entrance."
    } else {
        "Не понял команду. Например: включи свет в кухне или снимок вход"
    });
    let text = text
        .split_once(" / ")
        .map(|(english, russian)| if en { english } else { russian })
        .unwrap_or(text);
    let kb = InlineKeyboardMarkup::new(vec![
        vec![InlineKeyboardButton::callback(
            if en {
                "Choose a device"
            } else {
                "Выбрать устройство"
            },
            Payload::Control(crate::bot::router::ControlPayload::ListRooms).to_string(),
        )],
        vec![
            InlineKeyboardButton::callback(
                if en { "Help" } else { "Помощь" },
                Payload::Help.to_string(),
            ),
            super::screens::common::main_menu_button_lang(lang),
        ],
    ]);
    bot.send_message(chat, text).reply_markup(kb).await?;
    Ok(())
}

pub(crate) fn looks_like_text_command(text: &str) -> bool {
    let normalized = crate::bot::text_commands::normalize_command_text(text);
    normalized.starts_with("снимок ")
        || normalized.starts_with("видео ")
        || normalized.starts_with("архив ")
        || normalized.starts_with("snapshot ")
        || normalized.starts_with("video ")
        || normalized.starts_with("archive ")
        || crate::bot::text_commands::parse_device_text_command(&normalized).is_some()
}

pub(super) struct TrackedViewUpdate {
    config: Arc<AppConfig>,
    user_id: u64,
    token: Arc<tokio_util::sync::CancellationToken>,
    form_transition: Option<crate::models::FormTransition>,
}

impl TrackedViewUpdate {
    pub(super) fn new(
        config: &Arc<AppConfig>,
        user_id: u64,
        form_transition: Option<crate::models::FormTransition>,
    ) -> Self {
        Self {
            config: config.clone(),
            user_id,
            token: config.begin_view_update(user_id),
            form_transition,
        }
    }

    fn try_background(config: &Arc<AppConfig>, user_id: u64) -> Option<Self> {
        Some(Self {
            config: config.clone(),
            user_id,
            token: config.try_begin_view_update(user_id)?,
            form_transition: None,
        })
    }
}

impl Drop for TrackedViewUpdate {
    fn drop(&mut self) {
        drop(self.form_transition.take());
        self.config.finish_view_update(self.user_id, &self.token);
    }
}

pub async fn handle_voice_message(bot: Bot, msg: Message, config: Arc<AppConfig>) -> Result<()> {
    let Some(user) = msg.from.as_ref() else {
        return Ok(());
    };
    let user_id = user.id.0;
    let chat_id = msg.chat.id;
    let Some(slot) = db::user::reserve_admission_task() else {
        bot.send_message(
            chat_id,
            crate::i18n::t(config.default_language, "control.busy"),
        )
        .await?;
        return Ok(());
    };
    let message = msg.id;
    let reply_bot = bot.clone();
    let update = TrackedViewUpdate::new(&config, user_id, None);
    if slot.start(async move {
        let result = handle_voice_message_inner(
            &reply_bot,
            &msg,
            user_id,
            chat_id,
            config.clone(),
            &update.token,
        )
        .await;
        if let Err(error) = result {
            if !update.token.is_cancelled() {
                handle_voice_command_error(&reply_bot, chat_id, user_id, error, &config).await;
            }
        }
    }) {
        let _ = bot.delete_message(chat_id, message).await;
    }
    Ok(())
}

async fn handle_voice_command_error(
    bot: &Bot,
    chat_id: ChatId,
    user_id: u64,
    error: anyhow::Error,
    config: &Arc<AppConfig>,
) {
    let _ = error;
    let error = "Voice command failed / Не удалось обработать голосовую команду".to_string();
    let _ = db::activity_log::log(
        db::activity_log::NewActivity {
            user_id: Some(user_id),
            kind: "voice_command",
            entity_type: "command",
            entity_id: None,
            action: "voice",
            status: "error",
            message: Some(&error),
        },
        &config.db,
    )
    .await;
    let lang = db::get_user_language(user_id, &config.db)
        .await
        .ok()
        .flatten()
        .unwrap_or(config.default_language);
    let _ = bot
        .send_message(
            chat_id,
            if lang == crate::i18n::Language::En {
                "Could not process the voice command. Please try again."
            } else {
                "Не удалось обработать голосовую команду. Повторите ввод."
            },
        )
        .await;
}

async fn download_voice_attachment(
    bot: &Bot,
    path: &str,
    user_id: u64,
    max_bytes: u64,
    token: &tokio_util::sync::CancellationToken,
) -> Result<Option<crate::core::voice::TemporaryVoice>> {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;

    let (voice_file, mut destination) = tokio::select! {
        biased;
        _ = token.cancelled() => return Ok(None),
        created = crate::core::voice::TemporaryVoice::create(user_id) => created?,
    };
    let mut stream = bot.download_file_stream(path);
    let mut remaining = max_bytes;
    loop {
        let chunk = tokio::select! {
            biased;
            _ = token.cancelled() => return Ok(None),
            chunk = stream.next() => chunk,
        };
        let Some(chunk) = chunk else {
            break;
        };
        let chunk = chunk?;
        remaining = remaining.checked_sub(u64::try_from(chunk.len())?).context(
            "Voice download exceeds its size limit / Голосовой файл превышает допустимый размер",
        )?;
        tokio::select! {
            biased;
            _ = token.cancelled() => return Ok(None),
            written = destination.write_all(&chunk) => written?,
        }
    }
    tokio::select! {
        biased;
        _ = token.cancelled() => return Ok(None),
        flushed = destination.flush() => flushed?,
    }
    Ok(Some(voice_file))
}

async fn handle_voice_message_inner(
    bot: &Bot,
    msg: &Message,
    user_id: u64,
    chat_id: ChatId,
    config: Arc<AppConfig>,
    token: &tokio_util::sync::CancellationToken,
) -> Result<()> {
    use crate::core::commands::{self, VoiceCancelled, VoiceDispatch};

    if !config.voice_enabled {
        anyhow::bail!("голосовые команды выключены");
    }

    if !db::access::can_use_voice(user_id, config.root_user == user_id, &config.db).await? {
        anyhow::bail!("голосовые команды выключены для пользователя");
    }

    if config.voice_stt_provider != crate::options::VoiceSttProvider::HaPipeline {
        anyhow::bail!("выбранный STT provider пока не реализован");
    }
    let response_format = config.voice_response_format;

    let voice = msg.voice().context("voice-сообщение не найдено")?;
    if voice.duration.seconds() > config.voice_max_audio_duration_s {
        anyhow::bail!(
            "voice слишком длинный: максимум {}с",
            config.voice_max_audio_duration_s
        );
    }

    let max_bytes = config.voice_max_audio_size_mb.saturating_mul(1024 * 1024);
    if u64::from(voice.file.size) > max_bytes {
        anyhow::bail!(
            "voice слишком большой: максимум {} MB",
            config.voice_max_audio_size_mb
        );
    }

    let file = tokio::select! {
        biased;
        _ = token.cancelled() => return Ok(()),
        result = bot.get_file(voice.file.id.clone()) => result?,
    };
    if u64::from(file.size) > max_bytes {
        anyhow::bail!(
            "voice слишком большой: максимум {} MB",
            config.voice_max_audio_size_mb
        );
    }

    let Some(voice_file) =
        download_voice_attachment(bot, &file.path, user_id, max_bytes, token).await?
    else {
        return Ok(());
    };
    if token.is_cancelled() {
        return Ok(());
    }

    let lang = db::get_user_language(user_id, &config.db)
        .await?
        .unwrap_or(config.default_language);
    let progress = bot
        .send_message(
            chat_id,
            if lang == crate::i18n::Language::En {
                format!(
                    "⏳ Recognizing voice command… timeout {}s",
                    config.voice_stt_timeout_s
                )
            } else {
                format!(
                    "⏳ Распознаю голосовую команду… таймаут {}с",
                    config.voice_stt_timeout_s
                )
            },
        )
        .await?;
    let progress_deleted = Arc::new(tokio::sync::Mutex::new(false));
    let progress_id = progress.id;
    let cleanup = progress_deleted.clone();
    let cleanup_bot = bot.clone();
    let cleanup_delay = StdDuration::from_secs(config.voice_stt_timeout_s + 10);
    tokio::spawn(async move {
        tokio::time::sleep(cleanup_delay).await;
        if delete_voice_progress(&cleanup_bot, chat_id, progress_id, &cleanup)
            .await
            .is_err()
        {
            log::warn!("Voice progress deletion failed for {user_id}");
        }
    });

    let result = async {
        let pcm = tokio::select! {
            biased;
            _ = token.cancelled() => return Ok(()),
            decoded = crate::core::voice::decode_audio_file_to_pcm_mono(
                voice_file.clone(),
                config.voice_stt_sample_rate,
                config.voice_max_audio_duration_s,
                token,
            ) => decoded?,
        };
        let recognized = tokio::select! {
            biased;
            _ = token.cancelled() => return Ok(()),
            recognized = crate::ha::assist_pipeline::transcribe_pcm(
                &config.ha_url,
                &config.ha_token,
                config.voice_ha_pipeline_id.as_deref(),
                config.voice_stt_sample_rate,
                config.voice_stt_timeout_s,
                &pcm,
            ) => recognized?,
        };

        if token.is_cancelled() {
            return Ok(());
        }
        let lang = db::get_user_language(user_id, &config.db)
            .await?
            .unwrap_or(config.default_language);
        tokio::select! {
            biased;
            _ = token.cancelled() => return Ok(()),
            _ = bot.edit_message_text(
                chat_id,
                progress.id,
                if lang == crate::i18n::Language::En {
                    "Processing…"
                } else {
                    "Обрабатываю…"
                },
            ) => {},
        }
        if matches!(
            response_format,
            crate::options::VoiceResponseFormat::Voice | crate::options::VoiceResponseFormat::Both
        ) {
            log::debug!("Voice/TTS response format is configured; MVP sends text responses");
        }

        if config.voice_show_recognized_text {
            let sent = tokio::select! {
                biased;
                _ = token.cancelled() => return Ok(()),
                sent = bot.send_message(
                    chat_id,
                    format!(
                        "{}: {}",
                        if lang == crate::i18n::Language::En {
                            "Recognized"
                        } else {
                            "Распознано"
                        },
                        recognized
                    ),
                ) => sent?,
            };
            crate::bot::utils::spawn_delayed_delete(bot.clone(), chat_id, sent.id, 12);
        }

        let Some(admission) = db::user::admission_generation(user_id, &config.db).await? else {
            return Ok(());
        };
        let dispatch = VoiceDispatch::new(token);
        let execution = match commands::execute_voice_text_with_dispatch(
            user_id,
            config.root_user == user_id,
            &recognized,
            &config,
            Some(&dispatch),
        )
        .await
        {
            Ok(execution) => execution,
            Err(error) if error.is::<VoiceCancelled>() => return Ok(()),
            Err(_) if dispatch.attempted() => CommandExecution::Done {
                message: commands::unknown_message_for_language(lang),
                displayed_resources: Vec::new(),
                admission_generation: admission,
            },
            Err(error) => return Err(error),
        };

        if dispatch.attempted() && matches!(execution, CommandExecution::Done { .. }) {
            // The receipt belongs to the accepted request, even if navigation
            // cancelled this worker's view token while HA was responding.
            if deliver_command_execution(
                bot,
                chat_id,
                user_id,
                execution,
                config.clone(),
                CommandDelivery::AcceptedVoice,
            )
            .await
            .is_err()
            {
                log::warn!("Voice command receipt delivery failed for {user_id}");
            }
            return Ok(());
        }

        if matches!(execution, CommandExecution::NotACommand) {
            if !token.is_cancelled() {
                send_command_help(bot, chat_id, user_id, &config, None).await?;
            }
            return Ok(());
        }

        let pending_id = match &execution {
            CommandExecution::NeedsConfirmation { pending_id } => Some(*pending_id),
            _ => None,
        };
        let choice_id = match &execution {
            CommandExecution::NeedsChoice { choice_id } => Some(*choice_id),
            _ => None,
        };
        let delivered = if token.is_cancelled() {
            Ok(())
        } else {
            let _ = delete_voice_progress(bot, chat_id, progress_id, &progress_deleted).await;
            finish_voice_execution(bot, chat_id, user_id, execution, config.clone(), token).await
        };
        if token.is_cancelled() {
            if let Some(id) = pending_id {
                db::pending_commands::mark_cancelled(id, &config.db).await?;
            }
            if let Some(id) = choice_id {
                db::command_choices::cancel(id, user_id, &config.db).await?;
            }
        }
        delivered
    }
    .await;

    let _ = delete_voice_progress(bot, chat_id, progress_id, &progress_deleted).await;
    result
}

async fn delete_voice_progress(
    bot: &Bot,
    chat_id: ChatId,
    progress_id: MessageId,
    deleted: &tokio::sync::Mutex<bool>,
) -> Result<(), RequestError> {
    let mut deleted = deleted.lock().await;
    if !*deleted {
        *deleted = match bot.delete_message(chat_id, progress_id).await {
            Ok(_) | Err(RequestError::Api(teloxide::ApiError::MessageToDeleteNotFound)) => true,
            Err(error) => return Err(error),
        };
    }
    Ok(())
}

async fn finish_voice_execution(
    bot: &Bot,
    chat_id: ChatId,
    user_id: u64,
    execution: CommandExecution,
    config: Arc<AppConfig>,
    token: &tokio_util::sync::CancellationToken,
) -> Result<()> {
    let allowed = tokio::select! {
        biased;
        _ = token.cancelled() => return Ok(()),
        result = db::access::can_use_voice(user_id, user_id == config.root_user, &config.db) => result?,
    };
    if allowed {
        deliver_command_execution(
            bot,
            chat_id,
            user_id,
            execution,
            config,
            CommandDelivery::Interactive(Some(token)),
        )
        .await?;
    }
    Ok(())
}

async fn handle_text_command(
    bot: &Bot,
    chat_id: ChatId,
    user_id: u64,
    text: &str,
    config: Arc<AppConfig>,
) -> Result<bool> {
    let execution = crate::core::commands::execute_text(
        user_id,
        config.root_user == user_id,
        CommandSource::Text,
        text,
        &config,
    )
    .await?;

    if matches!(execution, CommandExecution::NotACommand) {
        return Ok(false);
    }

    apply_command_execution(bot, chat_id, user_id, execution, config).await?;
    Ok(true)
}

async fn apply_command_execution(
    bot: &Bot,
    chat_id: ChatId,
    user_id: u64,
    execution: CommandExecution,
    config: Arc<AppConfig>,
) -> Result<()> {
    deliver_command_execution(
        bot,
        chat_id,
        user_id,
        execution,
        config,
        CommandDelivery::Interactive(None),
    )
    .await
}

enum CommandDelivery<'a> {
    Interactive(Option<&'a tokio_util::sync::CancellationToken>),
    AcceptedVoice,
}

/// Cancellation here suppresses obsolete presentation after the action.
async fn deliver_command_execution(
    bot: &Bot,
    chat_id: ChatId,
    user_id: u64,
    execution: CommandExecution,
    config: Arc<AppConfig>,
    delivery: CommandDelivery<'_>,
) -> Result<()> {
    let cancellation = match delivery {
        CommandDelivery::Interactive(cancellation) => cancellation,
        CommandDelivery::AcceptedVoice => None,
    };
    if cancellation.is_some_and(|token| token.is_cancelled()) {
        return Ok(());
    }
    match execution {
        CommandExecution::Done {
            message,
            displayed_resources,
            admission_generation,
        } => {
            if chat_id.0 == user_id as i64
                && super::view_access::sources_allowed(&displayed_resources, user_id, &config)
                    .await?
            {
                let allowed = match delivery {
                    CommandDelivery::Interactive(_) => {
                        db::user::admission_is_current(user_id, &admission_generation, &config.db)
                            .await?
                    }
                    CommandDelivery::AcceptedVoice => {
                        db::access::can_receive_voice_result(
                            user_id,
                            user_id == config.root_user,
                            &admission_generation,
                            &config.db,
                        )
                        .await?
                    }
                };
                if allowed && !cancellation.is_some_and(|token| token.is_cancelled()) {
                    bot.send_message(chat_id, message).await?;
                }
            }
        }
        CommandExecution::NeedsConfirmation { pending_id, .. } => {
            let view = router(
                Payload::Command(CommandPayload::Result { id: pending_id }),
                user_id,
                config.clone(),
            )
            .await?;
            send_new_view_cancellable(bot, chat_id, user_id, view, config, cancellation).await?;
        }
        CommandExecution::OpenCameraArchive { camera_id } => {
            let view = router(
                Payload::Camera(CameraPayload::RecordingArchive { camera: camera_id }),
                user_id,
                config.clone(),
            )
            .await?;
            let message_id = config
                .sessions
                .get(&user_id)
                .map(|session| MessageId(session.last_menu_id));
            if let Some(message_id) = message_id {
                update_view_cancellable(
                    bot,
                    chat_id,
                    message_id,
                    user_id,
                    view,
                    config.clone(),
                    cancellation,
                )
                .await?;
            } else {
                send_new_view_cancellable(
                    bot,
                    chat_id,
                    user_id,
                    view,
                    config.clone(),
                    cancellation,
                )
                .await?;
            }
        }
        CommandExecution::SendCameraSnapshot { camera_id } => {
            spawn_camera_snapshot(bot.clone(), chat_id, user_id, camera_id, config, None)?;
        }
        CommandExecution::SendCameraClip { camera_id, seconds } => {
            spawn_video_delivery(
                chat_id,
                user_id,
                VideoTarget::Clip {
                    camera: camera_id,
                    seconds,
                },
                config,
                VideoReceipt {
                    bot: bot.clone(),
                    widget: false,
                    rendered: None,
                },
            )
            .await?;
        }
        CommandExecution::NeedsChoice { choice_id } => {
            let view = router(
                Payload::Command(CommandPayload::Choice {
                    id: choice_id,
                    page: 0,
                }),
                user_id,
                config.clone(),
            )
            .await?;
            send_new_view_cancellable(bot, chat_id, user_id, view, config, cancellation).await?;
        }
        CommandExecution::SavedResult { pending_id } => {
            let view = router(
                Payload::Command(CommandPayload::Result { id: pending_id }),
                user_id,
                config.clone(),
            )
            .await?;
            send_new_view_cancellable(bot, chat_id, user_id, view, config, cancellation).await?;
        }
        CommandExecution::NotACommand => {}
    }

    Ok(())
}

/// Routes that can ask for text before their view has been rendered.
pub(super) fn payload_opens_text_form(payload: &Payload) -> bool {
    use crate::bot::router::SettingsPayload;

    match payload {
        Payload::TemperatureInput { .. }
        | Payload::Personal(super::personal::PersonalPayload::QuietInput)
        | Payload::Settings(
            SettingsPayload::EditName { .. }
            | SettingsPayload::EditStateAlias { .. }
            | SettingsPayload::StateAliasEditContext { .. },
        )
        | Payload::AdminSettings(
            SettingsPayload::EditName { .. }
            | SettingsPayload::EditStateAlias { .. }
            | SettingsPayload::StateAliasEditContext { .. },
        )
        | Payload::Control(ControlPayload::QuickAction {
            cmd: DeviceCmd::EnterManualInput,
            ..
        })
        | Payload::Schedule(
            super::schedule_drafts::SchedulePayload::Start { .. }
            | super::schedule_drafts::SchedulePayload::Time { .. },
        ) => true,
        Payload::Admin(payload) => admin_opens_text_form(payload),
        _ => false,
    }
}

fn admin_opens_text_form(payload: &AdminPayload) -> bool {
    match payload {
        AdminPayload::PromptAddUser
        | AdminPayload::PromptDeleteUser
        | AdminPayload::EditUserAlias { .. }
        | AdminPayload::PromptAddCamera { .. }
        | AdminPayload::PromptAddRecordingRule { .. }
        | AdminPayload::PromptEditRecordingRule { .. }
        | AdminPayload::PromptEditRecordingRuleNumber { .. }
        | AdminPayload::PromptRecordingRuleActiveTimeCustom { .. }
        | AdminPayload::RecordingRuleEditPickSensorOperator { .. }
        | AdminPayload::WizardPickConditionOperator { .. }
        | AdminPayload::WizardPromptActiveTimeCustom
        | AdminPayload::WizardAdvancedCurrentText
        | AdminPayload::WizardResume { .. }
        | AdminPayload::PromptCreateRecordingRuleGroup
        | AdminPayload::PromptCreateRecordingRuleGroupForRoom { .. }
        | AdminPayload::PromptCreateRecordingRuleGroupForWizard
        | AdminPayload::PromptCreateRecordingRuleGroupForEdit { .. }
        | AdminPayload::PromptRenameRecordingRuleGroup { .. }
        | AdminPayload::PromptRenameRecordingRuleGroupForRoom { .. }
        | AdminPayload::PromptCreateActionGroup
        | AdminPayload::PromptRenameActionGroup { .. }
        | AdminPayload::PromptHaNativeActionAlias { .. }
        | AdminPayload::PromptCreateActionScheduleTime { .. } => true,
        AdminPayload::WizardPickMode { mode, .. } => mode.needs_value(),
        AdminPayload::WizardDraft { action, .. } => admin_opens_text_form(action),
        _ => false,
    }
}

pub(super) struct CallbackSlots {
    view: db::user::AdmissionTaskSlot,
    media: Option<db::user::AdmissionTaskSlot>,
}

impl CallbackSlots {
    pub(super) fn reserve_view() -> Option<Self> {
        Some(Self {
            view: db::user::reserve_admission_task()?,
            media: None,
        })
    }

    pub(super) fn reserve(payload: &Payload) -> Option<Self> {
        let view = db::user::reserve_admission_task()?;
        let media = if VideoTarget::from_payload(payload).is_some()
            || matches!(
                payload,
                Payload::Camera(CameraPayload::Snapshot { .. })
                    | Payload::Admin(AdminPayload::RoomCameraSnapshot { .. })
            ) {
            Some(db::user::reserve_admission_task()?)
        } else {
            None
        };
        Some(Self { view, media })
    }
}

pub(super) struct QueuedCallbackTemperature {
    room: i64,
    device: i64,
    generation: String,
    reply: crate::core::climate_control::TemperatureReply,
}

pub(super) async fn enqueue_callback_temperature(
    config: &Arc<AppConfig>,
    user_id: u64,
    payload: &Payload,
    deadline: Option<tokio::time::Instant>,
) -> Result<Option<QueuedCallbackTemperature>> {
    let Some((room, device, command)) = payload.temperature_command() else {
        return Ok(None);
    };
    // Critical targets still go through the ordinary confirmation route.
    if super::confirmations::is_critical_device(device, config)
        .await
        .unwrap_or(true)
    {
        return Ok(None);
    }
    let generation = db::admission_generation(user_id, &config.db)
        .await?
        .context("Access revoked")?;
    let reply = db::user::with_admission(
        db::user::Admission {
            user_id,
            generation: generation.clone(),
        },
        config
            .climate_controls
            .enqueue_before(config.clone(), user_id, device, command, deadline),
    )
    .await?;
    Ok(Some(QueuedCallbackTemperature {
        room,
        device,
        generation,
        reply,
    }))
}

impl QueuedCallbackTemperature {
    async fn deliver(
        self,
        bot: &Bot,
        (chat, message): (ChatId, MessageId),
        user: u64,
        config: &Arc<AppConfig>,
        token: &tokio_util::sync::CancellationToken,
        origin: Option<Payload>,
    ) -> Result<()> {
        let outcome = self
            .reply
            .await
            .context("Climate command worker stopped")
            .and_then(|result| result);
        let source =
            outcome
                .as_ref()
                .ok()
                .map(|result| crate::core::types::DisplaySource::Device {
                    id: self.device,
                    entity_id: result.entity_id.clone(),
                });
        let receipt_allowed = async || -> Result<bool> {
            if chat.0 != user as i64 {
                return Ok(false);
            }
            let visible = if let Some(source) = &source {
                super::view_access::sources_allowed(std::slice::from_ref(source), user, config)
                    .await
            } else {
                db::access::can_view_device(user, user == config.root_user, self.device, &config.db)
                    .await
            }?;
            Ok(visible
                && db::user::admission_is_current(user, &self.generation, &config.db).await?)
        };
        let lang = db::get_user_language(user, &config.db)
            .await
            .ok()
            .flatten()
            .unwrap_or(config.default_language);
        let receipt = match &outcome {
            Ok(result) => crate::bot::screens::control::temperature_command_notice(lang, result),
            Err(error) => {
                log::warn!("Temperature command failed for user {user}: {error}");
                crate::i18n::t(lang, "control.action_failed").into()
            }
        };
        if !receipt_allowed().await? {
            return Ok(());
        }
        let payload = origin.unwrap_or(Payload::Control(ControlPayload::DeviceControl {
            room: self.room,
            device: self.device,
        }));
        let view = tokio::select! {
            biased;
            _ = token.cancelled() => None,
            view = router(payload, user, config.clone()) => view.ok(),
        };
        let mut delivered = false;
        if let Some(mut view) = view {
            view.displayed_resources.extend(source.clone());
            if outcome.is_ok() {
                view.notice = Some(receipt.clone());
            } else {
                view.alert = Some(receipt.clone());
            }
            if update_view_observed(
                bot,
                chat,
                message,
                user,
                view,
                config.clone(),
                ViewUpdateObservation {
                    cancellation: Some(token),
                    delivered: Some(&mut delivered),
                    expected_context: None,
                },
            )
            .await
            .is_err()
            {
                log::warn!("Climate view receipt failed for user {user}");
            }
        }
        if !delivered && receipt_allowed().await? {
            bot.send_message(chat, receipt)
                .await
                .map_err(|_| anyhow::anyhow!("Climate chat receipt failed"))?;
        }
        Ok(())
    }
}

pub(super) fn callback_exports_chart(payload: &Payload) -> bool {
    matches!(
        payload,
        Payload::Control(ControlPayload::QuickAction {
            cmd: DeviceCmd::ExportChart,
            ..
        })
    )
}

enum ClassicCallbackRejection {
    Ignore,
    Busy,
    ClimateBusy,
    Claim(anyhow::Error),
}

async fn accept_classic_callback(
    query: &CallbackQuery,
    config: &Arc<AppConfig>,
    payload: &Payload,
) -> Result<(CallbackSlots, Option<QueuedCallbackTemperature>), ClassicCallbackRejection> {
    use ClassicCallbackRejection::{Busy, Claim, ClimateBusy, Ignore};

    if !matches!(payload, Payload::Control(ControlPayload::QuickAction { cmd, .. })
        if super::router::action_requires_control(cmd))
    {
        return Ok((CallbackSlots::reserve(payload).ok_or(Busy)?, None));
    }
    let user = query.from.id.0;
    let message = query.message.as_ref().ok_or(Ignore)?;
    if !message.chat().is_private() || message.chat().id.0 != user as i64 || message.id().0 <= 0 {
        return Err(Ignore);
    }
    let current_classic_menu = || {
        config.sessions.get(&user).is_some_and(|session| {
            session.last_menu_id == message.id().0
                && match session.ui_message_mode {
                    UiMessageMode::Photo | UiMessageMode::Text => true,
                    // Legacy persisted menus can predate the mode column.
                    UiMessageMode::Unknown => message
                        .regular_message()
                        .is_some_and(|menu| menu.text().is_some() || menu.photo().is_some()),
                    UiMessageMode::Html => false,
                }
        })
    };
    if !current_classic_menu() {
        return Err(Ignore);
    }
    // Validate the same anchor through claim and climate enqueue. A slow
    // Telegram edit must not delay the acknowledgement of a competing tap.
    let ui_lock = config.ui_lock_for(user);
    let _guard = ui_lock.try_lock().map_err(|_| Busy)?;
    if !current_classic_menu() {
        return Err(Ignore);
    }
    let slots = CallbackSlots::reserve(payload).ok_or(Busy)?;
    let generation = db::admission_generation(user, &config.db)
        .await
        .map_err(Claim)?
        .ok_or(Ignore)?;
    let claimed =
        db::ui_confirmations::claim_telegram_callback(user, &generation, &query.id.0, &config.db)
            .await
            .map_err(Claim)?;
    if !claimed {
        return Err(Ignore);
    }
    let temperature = enqueue_callback_temperature(config, user, payload, None)
        .await
        .map_err(|_| ClimateBusy)?;
    Ok((slots, temperature))
}

/// Основной диспетчер нажатий на кнопки.
pub async fn handle_callback(
    bot: Bot,
    q: CallbackQuery,
    config: Arc<AppConfig>,
    dialogue: MyDialogue,
    widget_deadline: Option<tokio::time::Instant>,
) -> Result<()> {
    let user_id = q.from.id.0;
    let widget = super::html_ui::is_widget(&q);
    let (payload, slots, widget_update, temperature_request) = if widget {
        let Some(accepted) =
            super::html_ui::resolve_for_callback(&bot, &q, &config, widget_deadline).await?
        else {
            return Ok(());
        };
        (
            accepted.payload,
            accepted.slots,
            accepted.update,
            accepted.temperature,
        )
    } else {
        let data = q.data.as_ref().context("No callback data")?;
        let payload = match Payload::from_string(data) {
            Ok(payload) => payload,
            Err(_) => {
                let _ = super::html_ui::answer(
                    &bot,
                    &q,
                    "Кнопка устарела. Откройте меню командой /start.",
                )
                .await;
                return Ok(());
            }
        };
        let (slots, temperature) = match accept_classic_callback(&q, &config, &payload).await {
            Ok(accepted) => accepted,
            Err(rejection) => {
                let text = match &rejection {
                    ClassicCallbackRejection::Ignore => "",
                    ClassicCallbackRejection::Busy => {
                        crate::i18n::t(config.default_language, "control.busy")
                    }
                    ClassicCallbackRejection::ClimateBusy => {
                        let lang = db::get_user_language(user_id, &config.db)
                            .await
                            .ok()
                            .flatten()
                            .unwrap_or(config.default_language);
                        crate::i18n::t(lang, "climate.busy")
                    }
                    ClassicCallbackRejection::Claim(_) => {
                        crate::i18n::t(config.default_language, "control.action_failed")
                    }
                };
                let _ = super::html_ui::answer(&bot, &q, text).await;
                return match rejection {
                    ClassicCallbackRejection::Claim(error) => Err(error),
                    _ => Ok(()),
                };
            }
        };
        (payload, slots, None, temperature)
    };
    let msg = q.message.as_ref().context("Message missing")?;
    let CallbackSlots { view: slot, media } = slots;
    if !widget {
        if let Payload::Command(CommandPayload::ConfirmReviewed { id, scope }) = &payload {
            return handle_classic_reviewed_confirmation(bot, &q, config, slot, *id, *scope).await;
        }
    }
    if let Some(cancel) = (!widget)
        .then(|| CommandCancellation::from_payload(&payload))
        .flatten()
    {
        return handle_classic_command_cancel(bot, &q, config, slot, cancel).await;
    }
    if callback_exports_chart(&payload) {
        let _slot = slot;
        return super::html_ui::chart_export::send(&bot, &q, &config, &payload).await;
    }
    // Replace the previous token atomically. An accepted callback owns the
    // foreground while its acknowledgement and rendering are in flight.
    let update = widget_update.unwrap_or_else(|| {
        let form_transition = config.begin_form_transition(
            user_id,
            Some(msg.id().0),
            payload_opens_text_form(&payload),
        );
        TrackedViewUpdate::new(&config, user_id, form_transition)
    });
    config
        .active_dialogues
        .entry(user_id)
        .or_insert_with(|| dialogue.clone());
    let is_chart = payload.is_chart_navigation();
    let lang = db::get_user_language(user_id, &config.db)
        .await
        .ok()
        .flatten()
        .unwrap_or(config.default_language);
    let is_background_view = is_chart
        || payload.is_device_view()
        || payload.is_navigation_view()
        || temperature_request.is_some();
    let answer_text = if temperature_request.is_some() {
        crate::i18n::t(lang, "climate.queued")
    } else if is_chart {
        crate::i18n::t(lang, "sensor.loading")
    } else if is_background_view {
        crate::i18n::t(lang, "control.loading")
    } else if matches!(&payload, Payload::Control(crate::bot::router::ControlPayload::QuickAction { cmd, .. }) if crate::bot::router::action_requires_control(cmd))
    {
        crate::i18n::t(lang, "control.accepted")
    } else {
        ""
    };
    if !super::html_ui::is_widget(&q) {
        let _ = super::html_ui::answer(&bot, &q, answer_text).await;
    }

    if is_background_view {
        let write_origin = super::html_ui::device_write_origin(&config, user_id, &payload);
        let chat_id = msg.chat().id;
        let message_id = msg.id();
        start_callback_work(Some(slot), async move {
            let token = update.token.clone();
            let result = async {
                if let Some(temperature) = temperature_request {
                    return temperature
                        .deliver(
                            &bot,
                            (chat_id, message_id),
                            user_id,
                            &config,
                            &token,
                            write_origin,
                        )
                        .await;
                }
                let view = tokio::select! {
                    biased;
                    _ = token.cancelled() => return Ok(()),
                    result = router(payload, user_id, config.clone()) => result?,
                };
                update_view_cancellable(
                    &bot,
                    chat_id,
                    message_id,
                    user_id,
                    view,
                    config.clone(),
                    Some(&token),
                )
                .await
            }
            .await;
            drop(update);
            if let Err(error) = result {
                log::warn!("Device view update failed for user {}: {}", user_id, error);
                if !token.is_cancelled() {
                    let _ = bot
                        .send_message(
                            chat_id,
                            crate::i18n::t(
                                lang,
                                if is_chart {
                                    "sensor.load_failed"
                                } else {
                                    "control.load_failed"
                                },
                            ),
                        )
                        .await;
                }
            }
        })?;
        return Ok(());
    }

    if let Payload::Command(command_payload) = payload {
        let chat_id = msg.chat().id;
        let message_id = msg.id();
        start_callback_work(Some(slot), async move {
            let token = update.token.clone();
            let result = handle_command_callback(
                &bot,
                chat_id,
                message_id,
                user_id,
                command_payload,
                config.clone(),
                &token,
            )
            .await;
            if result.is_err() && !token.is_cancelled() {
                let _ = send_command_help(&bot, chat_id, user_id, &config, Some("Command unavailable. Check states / Команда недоступна. Проверьте состояния.")).await;
            }
            drop(update);
        })?;
        return Ok(());
    }

    // Once accepted, a write finishes independently of navigation. Only its
    // obsolete screen is cancelled; cancelling the HA future could lose a receipt.
    let accepted_write = matches!(
        &payload,
        Payload::Control(
            crate::bot::router::ControlPayload::ConfirmAction { .. }
                | crate::bot::router::ControlPayload::ExecuteActionGroup { .. }
                | crate::bot::router::ControlPayload::ExecuteHaNativeAction { .. }
        ) | Payload::Admin(
            AdminPayload::ExecuteActionGroup { .. } | AdminPayload::ExecuteHaNativeAction { .. }
        )
    ) || matches!(&payload, Payload::Control(crate::bot::router::ControlPayload::QuickAction { cmd, .. }) if crate::bot::router::action_requires_control(cmd));
    if accepted_write {
        let write_origin = super::html_ui::device_write_origin(&config, user_id, &payload);
        let chat = msg.chat().id;
        let message = msg.id();
        start_callback_work(Some(slot), async move {
            let token = update.token.clone();
            let result = async {
                let payload = super::confirmations::prepare_legacy_callback(
                    payload,
                    user_id,
                    chat.0,
                    message.0,
                    config.clone(),
                )
                .await?;
                let mut view = router(payload, user_id, config.clone()).await?;
                if let Some(
                    origin @ Payload::Control(crate::bot::router::ControlPayload::DeviceControl {
                        room,
                        ..
                    }),
                ) = write_origin
                {
                    if view.payload
                        == Payload::Control(crate::bot::router::ControlPayload::RoomDetail { room })
                    {
                        let mut restored = router(origin, user_id, config.clone()).await?;
                        restored.notice = view.notice.take().or(restored.notice);
                        restored.alert = view.alert.take().or(restored.alert);
                        view = restored;
                    }
                }
                Ok::<_, anyhow::Error>(view)
            }
            .await;
            match result {
                Ok(view) => {
                    if let Err(error) = update_view_cancellable(
                        &bot,
                        chat,
                        message,
                        user_id,
                        view,
                        config.clone(),
                        Some(&token),
                    )
                    .await
                    {
                        log::warn!("Accepted action result delivery failed for {user_id}: {error}");
                    }
                }
                Err(error) => {
                    log::warn!("Accepted action failed for {user_id}: {error}");
                    if !token.is_cancelled() {
                        let _ = bot
                            .send_message(chat, crate::i18n::t(lang, "control.load_failed"))
                            .await;
                    }
                }
            }
            drop(update);
        })?;
        return Ok(());
    }
    let (payload, video_rendered) = handle_camera_media_action(
        &bot,
        msg.chat().id,
        user_id,
        payload,
        &config,
        widget,
        media,
    )
    .await?;
    let chat_id = msg.chat().id;
    let message_id = msg.id();
    start_callback_work(Some(slot), async move {
        let token = update.token.clone();
        let result = async {
            let view = router(payload, user_id, config.clone()).await?;
            if token.is_cancelled() {
                return Ok(());
            }
            update_view_cancellable(
                &bot,
                chat_id,
                message_id,
                user_id,
                view,
                config.clone(),
                Some(&token),
            )
            .await
        }
        .await;
        drop(update);
        if let Some(rendered) = video_rendered {
            let _ = rendered.send(());
        }
        if let Err(error) = result {
            log::warn!("UI callback failed for {user_id}: {error}");
            if !token.is_cancelled() {
                let _ = bot
                    .send_message(chat_id, crate::i18n::t(lang, "control.load_failed"))
                    .await;
            }
        }
    })?;
    Ok(())
}

fn start_callback_work(
    slot: Option<db::user::AdmissionTaskSlot>,
    work: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<()> {
    if let Some(slot) = slot {
        anyhow::ensure!(slot.start(work), "Callback worker stopped before dispatch");
    } else {
        db::user::spawn_with_admission(work);
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum CommandCancellation {
    Confirmation(i64),
    Choice(i64),
}

impl CommandCancellation {
    fn from_payload(payload: &Payload) -> Option<Self> {
        match payload {
            Payload::Command(CommandPayload::Cancel { id }) => Some(Self::Confirmation(*id)),
            Payload::Command(CommandPayload::CancelChoice { id }) => Some(Self::Choice(*id)),
            _ => None,
        }
    }

    fn matches(self, screen: CommandPayload) -> bool {
        match (self, screen) {
            (Self::Confirmation(expected), CommandPayload::Result { id })
            | (Self::Choice(expected), CommandPayload::Choice { id, .. }) => expected == id,
            _ => false,
        }
    }

    async fn destination(self, user: u64, config: &AppConfig) -> Result<Option<Payload>> {
        match self {
            Self::Confirmation(id) => Ok(db::pending_commands::get_pending(id, user, &config.db)
                .await?
                .filter(|pending| pending.is_active())
                .map(|_| Payload::Command(CommandPayload::Result { id }))),
            Self::Choice(id) => Ok(db::command_choices::get(id, user, &config.db)
                .await?
                .filter(|choice| {
                    choice.status == "pending" && choice.expires_at > Utc::now().timestamp()
                })
                .map(|choice| command_choice_back(Some(choice)))),
        }
    }

    async fn apply(self, user: u64, generation: &str, config: &AppConfig) -> Result<bool> {
        match self {
            Self::Confirmation(id) => {
                db::pending_commands::cancel_active_review(id, user, generation, &config.db).await
            }
            Self::Choice(id) => {
                db::command_choices::cancel_for_admission(id, user, generation, &config.db).await
            }
        }
    }
}

async fn handle_classic_command_cancel(
    bot: Bot,
    query: &CallbackQuery,
    config: Arc<AppConfig>,
    slot: db::user::AdmissionTaskSlot,
    cancel: CommandCancellation,
) -> Result<()> {
    let user = query.from.id.0;
    let message = query.message.as_ref().context("Message missing")?;
    let (chat, anchor) = (message.chat().id, message.id());
    let lock = config.ui_lock_for(user);
    let accepted = async {
        let _guard = lock.lock().await;
        if chat.0 != user as i64
            || config
                .sessions
                .get(&user)
                .is_none_or(|session| session.ui_message_mode == UiMessageMode::Html)
        {
            return Ok(None);
        }
        let Some(context) =
            command_screen_context(&config, user, anchor, |screen| cancel.matches(screen)).await?
        else {
            return Ok(None);
        };
        let Some(generation) = db::admission_generation(user, &config.db).await? else {
            return Ok(None);
        };
        let Some(destination) = cancel.destination(user, &config).await? else {
            return Ok(None);
        };
        if !is_current_session(&config, user, anchor, &context) {
            return Ok(None);
        }
        let transition = config.begin_form_transition(user, Some(anchor.0), false);
        let update = TrackedViewUpdate::new(&config, user, transition);
        Ok::<_, anyhow::Error>(Some((context, generation, destination, update)))
    }
    .await;
    let _ = super::html_ui::answer(&bot, query, "").await;
    let Some((context, generation, destination, update)) = accepted? else {
        return Ok(());
    };
    start_callback_work(Some(slot), async move {
        let token = &update.token;
        let result = async {
            {
                let _guard = tokio::select! {
                    biased;
                    _ = token.cancelled() => return Ok(()),
                    guard = lock.lock() => guard,
                };
                if token.is_cancelled()
                    || !is_current_session(&config, user, anchor, &context)
                    || !cancel.apply(user, &generation, &config).await?
                {
                    return Ok(());
                }
            }
            let mut view = router(destination.for_refresh(), user, config.clone()).await?;
            view.admission_generation = Some(generation);
            update_view_observed(
                &bot,
                chat,
                anchor,
                user,
                view,
                config,
                ViewUpdateObservation {
                    cancellation: Some(token),
                    delivered: None,
                    expected_context: Some(&context),
                },
            )
            .await
        }
        .await;
        if result.is_err() && !token.is_cancelled() {
            log::warn!("Command cancellation could not finish for user {user}");
        }
    })
}

fn command_choice_back(choice: Option<db::command_choices::Choice>) -> Payload {
    choice
        .and_then(|record| {
            serde_json::from_str::<crate::core::commands::ChoiceContext>(&record.context_json).ok()
        })
        .map_or(Payload::Home, |context| context.back)
}

struct ReviewedCommandOrigin {
    chat_id: ChatId,
    message_id: MessageId,
    user_id: u64,
    pending_id: i64,
    generation: String,
}

struct ReviewedConfirmationLease {
    config: Arc<AppConfig>,
    user_id: u64,
    pending_id: i64,
    generation: String,
    delivery: Arc<crate::models::ReviewedConfirmationDelivery>,
}

impl ReviewedConfirmationLease {
    fn is_current(&self) -> bool {
        self.config
            .dialogue_generations
            .get(&self.user_id)
            .filter(|admission| admission.generation == self.generation)
            .and_then(|admission| {
                admission
                    .reviewed_confirmations
                    .get(&self.pending_id)
                    .map(|delivery| Arc::ptr_eq(delivery, &self.delivery))
            })
            .unwrap_or(false)
    }
}

impl Drop for ReviewedConfirmationLease {
    fn drop(&mut self) {
        if let Some(mut admission) = self
            .config
            .dialogue_generations
            .get_mut(&self.user_id)
            .filter(|admission| admission.generation == self.generation)
        {
            if admission
                .reviewed_confirmations
                .get(&self.pending_id)
                .is_some_and(|delivery| Arc::ptr_eq(delivery, &self.delivery))
            {
                admission.reviewed_confirmations.remove(&self.pending_id);
            }
        }
    }
}

async fn handle_classic_reviewed_confirmation(
    bot: Bot,
    query: &CallbackQuery,
    config: Arc<AppConfig>,
    slot: db::user::AdmissionTaskSlot,
    pending_id: i64,
    scope: [u8; 16],
) -> Result<()> {
    let user_id = query.from.id.0;
    let message = query.message.as_ref().context("Message missing")?;
    let (chat_id, message_id) = (message.chat().id, message.id());
    let lock = config.ui_lock_for(user_id);
    let accepted = async {
        use std::sync::atomic::Ordering;
        let _guard = lock.lock().await;
        let Some(generation) = db::admission_generation(user_id, &config.db).await? else {
            return Ok(None);
        };
        if chat_id.0 != user_id as i64 {
            return Ok(None);
        }
        let active = config
            .dialogue_generations
            .get(&user_id)
            .filter(|admission| admission.generation == generation)
            .and_then(|admission| {
                admission
                    .reviewed_confirmations
                    .get(&pending_id)
                    .map(|delivery| (delivery.scope, delivery.claimed.load(Ordering::Acquire)))
            });
        if let Some((active_scope, claimed)) = active {
            // A new review can supersede an obsolete tap only while neither can
            // have sent a command. An identical tap shares that pending outcome.
            if claimed
                || active_scope == scope
                || !crate::core::commands::reviewed_confirmation_is_current(
                    user_id,
                    pending_id,
                    scope,
                    &generation,
                    &config,
                )
                .await?
            {
                return Ok(None);
            }
        }
        let transition = config.begin_form_transition(user_id, Some(message_id.0), false);
        let Some(mut admission) = config
            .dialogue_generations
            .get_mut(&user_id)
            .filter(|admission| admission.generation == generation)
        else {
            return Ok(None);
        };
        let update = TrackedViewUpdate::new(&config, user_id, transition);
        let delivery = Arc::new(crate::models::ReviewedConfirmationDelivery {
            scope,
            claimed: false.into(),
        });
        admission
            .reviewed_confirmations
            .insert(pending_id, delivery.clone());
        let origin = ReviewedCommandOrigin {
            chat_id,
            message_id,
            user_id,
            pending_id,
            generation,
        };
        let lease = ReviewedConfirmationLease {
            config: config.clone(),
            user_id,
            pending_id,
            generation: origin.generation.clone(),
            delivery,
        };
        Ok::<_, anyhow::Error>(Some((origin, update, lease)))
    }
    .await;
    let (origin, update, lease) = match accepted {
        Ok(Some(accepted)) => accepted,
        other => {
            let _ = super::html_ui::answer(&bot, query, "").await;
            return other.map(|_| ());
        }
    };
    let query = query.clone();
    start_callback_work(Some(slot), async move {
        use std::sync::atomic::Ordering;
        // The dispatcher handles updates in a chat serially. A slow ACK must
        // leave it free to accept /cancel before the database claim.
        let _ = super::html_ui::answer(&bot, &query, "").await;
        let token = &update.token;
        let result = async {
            let execution = {
                let guard = lock.lock().await;
                if !lease.is_current() {
                    return Ok(());
                }
                crate::core::commands::confirm_reviewed_pending(
                    user_id,
                    user_id == config.root_user,
                    pending_id,
                    scope,
                    &config,
                    || {
                        lease.delivery.claimed.store(true, Ordering::Release);
                        drop(guard);
                    },
                )
                .await?
            };
            // A tap that affected only a read must allow a genuinely reviewed retry.
            if !lease.delivery.claimed.load(Ordering::Acquire) {
                drop(lease);
            }
            deliver_reviewed_command(&bot, origin, execution, config.clone(), token).await
        }
        .await;
        if result.is_err() && !token.is_cancelled() {
            let _ = send_command_help(
                &bot,
                chat_id,
                user_id,
                &config,
                Some(
                    "Command unavailable. Check states / Команда недоступна. Проверьте состояния.",
                ),
            )
            .await;
        }
    })
}

async fn handle_command_callback(
    bot: &Bot,
    chat_id: ChatId,
    message_id: MessageId,
    user_id: u64,
    payload: CommandPayload,
    config: Arc<AppConfig>,
    token: &tokio_util::sync::CancellationToken,
) -> Result<()> {
    match payload {
        CommandPayload::ConfirmReviewed { id, scope } => {
            let Some(generation) = db::admission_generation(user_id, &config.db).await? else {
                return Ok(());
            };
            let execution = db::user::with_admission(
                db::user::Admission {
                    user_id,
                    generation: generation.clone(),
                },
                crate::core::commands::confirm_reviewed_pending(
                    user_id,
                    user_id == config.root_user,
                    id,
                    scope,
                    &config,
                    || (),
                ),
            )
            .await?;
            let origin = ReviewedCommandOrigin {
                chat_id,
                message_id,
                user_id,
                pending_id: id,
                generation,
            };
            deliver_reviewed_command(bot, origin, execution, config, token).await?;
        }
        CommandPayload::Cancel { id } => {
            crate::core::commands::cancel_pending(user_id, id, &config).await?;
            let view = router(
                Payload::Command(CommandPayload::Result { id }),
                user_id,
                config.clone(),
            )
            .await?;
            update_view_cancellable(bot, chat_id, message_id, user_id, view, config, Some(token))
                .await?;
        }
        CommandPayload::Choose { id, target } => {
            match crate::core::commands::choose_target(user_id, id, target, &config).await {
                Ok(execution) => {
                    if !token.is_cancelled() {
                        deliver_command_execution(
                            bot,
                            chat_id,
                            user_id,
                            execution,
                            config,
                            CommandDelivery::Interactive(Some(token)),
                        )
                        .await?;
                    }
                }
                Err(_) if !token.is_cancelled() => {
                    send_command_help(bot, chat_id, user_id, &config, Some("Choice unavailable or expired. Repeat the command / Выбор недоступен или истёк. Повторите команду.")).await?;
                }
                Err(_) => {}
            }
        }
        CommandPayload::CancelChoice { id } => {
            let back =
                command_choice_back(db::command_choices::get(id, user_id, &config.db).await?);
            db::command_choices::cancel(id, user_id, &config.db).await?;
            let view = router(back.for_refresh(), user_id, config.clone()).await?;
            update_view_cancellable(bot, chat_id, message_id, user_id, view, config, Some(token))
                .await?;
        }
        read @ (CommandPayload::Choice { .. }
        | CommandPayload::Result { .. }
        | CommandPayload::Confirm { .. }) => {
            let view = router(
                Payload::Command(read).for_refresh(),
                user_id,
                config.clone(),
            )
            .await?;
            update_view_cancellable(bot, chat_id, message_id, user_id, view, config, Some(token))
                .await?;
        }
    }

    Ok(())
}

async fn deliver_reviewed_command(
    bot: &Bot,
    origin: ReviewedCommandOrigin,
    execution: Option<CommandExecution>,
    config: Arc<AppConfig>,
    token: &tokio_util::sync::CancellationToken,
) -> Result<()> {
    let ReviewedCommandOrigin {
        chat_id,
        message_id,
        user_id,
        pending_id: id,
        generation,
    } = origin;
    let Some(execution) = execution else {
        let Some(context) = command_result_context(&config, user_id, message_id, id).await? else {
            return Ok(());
        };
        let mut view = router(
            Payload::Command(CommandPayload::Result { id }),
            user_id,
            config.clone(),
        )
        .await?;
        view.admission_generation = Some(generation);
        update_view_observed(
            bot,
            chat_id,
            message_id,
            user_id,
            view,
            config,
            ViewUpdateObservation {
                cancellation: Some(token),
                delivered: None,
                expected_context: Some(&context),
            },
        )
        .await?;
        return Ok(());
    };
    let replace_command_view = {
        let ui_lock = config.ui_lock_for(user_id);
        let _guard = tokio::select! {
            biased;
            _ = token.cancelled() => return Ok(()),
            guard = ui_lock.lock() => guard,
        };
        let current = command_result_context(&config, user_id, message_id, id).await?;
        if chat_id.0 != user_id as i64
            || !db::user::admission_is_current(user_id, &generation, &config.db).await?
        {
            return Ok(());
        }
        if token.is_cancelled() {
            return Ok(());
        }
        if current.is_some_and(|context| is_current_session(&config, user_id, message_id, &context))
        {
            let form = FormDelivery::capture(&config, user_id, &generation, Some(message_id));
            let deleted = bot.delete_message(chat_id, message_id).await;
            form.observe(&deleted).await;
            true
        } else {
            false
        }
    };
    if !replace_command_view {
        return send_saved_command_receipt(bot, chat_id, user_id, id, generation, config).await;
    }
    deliver_command_execution(
        bot,
        chat_id,
        user_id,
        execution,
        config,
        CommandDelivery::Interactive(Some(token)),
    )
    .await
}

async fn command_result_context(
    config: &AppConfig,
    user_id: u64,
    message_id: MessageId,
    pending_id: i64,
) -> Result<Option<String>> {
    command_screen_context(
        config,
        user_id,
        message_id,
        |screen| matches!(screen, CommandPayload::Result { id } if id == pending_id),
    )
    .await
}

async fn command_screen_context(
    config: &AppConfig,
    user_id: u64,
    message_id: MessageId,
    matches_screen: impl FnOnce(CommandPayload) -> bool,
) -> Result<Option<String>> {
    let Some(context) = config.sessions.get(&user_id).and_then(|session| {
        (session.last_menu_id == message_id.0).then(|| session.current_context.clone())
    }) else {
        return Ok(None);
    };
    let matches_command = current_input_payload(config, user_id)
        .await?
        .map(|payload| payload.for_refresh())
        .is_some_and(|payload| match payload {
            Payload::Command(screen) => matches_screen(screen),
            _ => false,
        });
    Ok(
        (matches_command && is_current_session(config, user_id, message_id, &context))
            .then_some(context),
    )
}

async fn send_saved_command_receipt(
    bot: &Bot,
    chat_id: ChatId,
    user_id: u64,
    pending_id: i64,
    generation: String,
    config: Arc<AppConfig>,
) -> Result<()> {
    let pending = db::pending_commands::get_pending(pending_id, user_id, &config.db).await?;
    let mut displayed_resources = Vec::new();
    let (text, _) = crate::core::commands::pending_result_text_tracked(
        user_id,
        pending.as_ref(),
        &generation,
        &config,
        |source| displayed_resources.push(source),
    )
    .await?;
    for message in super::text_pages::split_message(&text) {
        apply_command_execution(
            bot,
            chat_id,
            user_id,
            CommandExecution::Done {
                message,
                displayed_resources: displayed_resources.clone(),
                admission_generation: generation.clone(),
            },
            config.clone(),
        )
        .await?;
    }
    Ok(())
}

async fn handle_camera_media_action(
    bot: &Bot,
    chat_id: ChatId,
    user_id: u64,
    payload: Payload,
    config: &Arc<AppConfig>,
    widget: bool,
    media_slot: Option<db::user::AdmissionTaskSlot>,
) -> Result<(Payload, Option<tokio::sync::oneshot::Sender<()>>)> {
    if let Some(target) = VideoTarget::from_payload(&payload) {
        let next = match payload {
            Payload::Admin(AdminPayload::RoomCameraClip { room, camera, .. }) => {
                Payload::Admin(AdminPayload::RoomCameraDetail { room, camera })
            }
            _ => payload.for_refresh(),
        };
        if matches!(next, Payload::Admin(_)) && user_id != config.root_user {
            return Ok((next, None));
        }
        let (rendered, settled) = tokio::sync::oneshot::channel();
        spawn_video_delivery_with_slot(
            chat_id,
            user_id,
            target,
            config.clone(),
            VideoReceipt {
                bot: bot.clone(),
                widget,
                rendered: Some(settled),
            },
            media_slot,
        )
        .await?;
        return Ok((next, Some(rendered)));
    }

    let next = match payload {
        Payload::Camera(CameraPayload::Snapshot { id }) => {
            spawn_camera_snapshot(
                bot.clone(),
                chat_id,
                user_id,
                id,
                config.clone(),
                media_slot,
            )?;
            Payload::Camera(CameraPayload::CameraDetail { id })
        }
        Payload::Admin(AdminPayload::RoomCameraSnapshot { room, camera }) => {
            if user_id == config.root_user {
                spawn_camera_snapshot(
                    bot.clone(),
                    chat_id,
                    user_id,
                    camera,
                    config.clone(),
                    media_slot,
                )?;
            }
            Payload::Admin(AdminPayload::RoomCameraDetail { room, camera })
        }
        payload => payload,
    };
    Ok((next, None))
}

fn spawn_camera_snapshot(
    bot: Bot,
    chat_id: ChatId,
    user_id: u64,
    camera_id: i64,
    config: Arc<AppConfig>,
    media_slot: Option<db::user::AdmissionTaskSlot>,
) -> Result<()> {
    start_callback_work(media_slot, async move {
        if let Err(error) = send_camera_snapshot(&bot, chat_id, user_id, camera_id, &config).await {
            log::warn!(
                "Failed to send camera snapshot for user {} camera {}: {}",
                user_id,
                camera_id,
                error
            );
        }
    })
}

async fn spawn_video_delivery(
    chat_id: ChatId,
    user_id: u64,
    target: VideoTarget,
    config: Arc<AppConfig>,
    receipt: VideoReceipt,
) -> Result<()> {
    spawn_video_delivery_with_slot(chat_id, user_id, target, config, receipt, None).await
}

async fn spawn_video_delivery_with_slot(
    chat_id: ChatId,
    user_id: u64,
    target: VideoTarget,
    config: Arc<AppConfig>,
    receipt: VideoReceipt,
    media_slot: Option<db::user::AdmissionTaskSlot>,
) -> Result<()> {
    // Acquire admission and the overlap guard before the callback renders its receipt.
    let access = CameraDeliveryAccess::new(chat_id, user_id, target.camera(), &config).await?;
    let bot = receipt.bot.clone();
    let Some(operation) = config.html_ui.media.begin(
        &config,
        user_id,
        &access.generation,
        target.clone(),
        receipt,
    ) else {
        return Ok(());
    };
    start_callback_work(media_slot, async move {
        let result = match target {
            VideoTarget::Clip { camera, seconds } => {
                send_camera_clip(&bot, chat_id, user_id, camera, seconds, &config, &access).await
            }
            VideoTarget::Segment {
                session, segment, ..
            } => send_recording_segment(&bot, chat_id, session, segment, &access).await,
            VideoTarget::All { session, .. } => {
                send_recording_all(&bot, chat_id, session, &access).await
            }
        };
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(error) => {
                // Do not print a transport error: it may contain the bot token.
                log::warn!("operation=video_delivery user={} result=failed", user_id);
                VideoOutcome::from_error(&error)
            }
        };
        operation.complete(outcome).await;
    })
}

pub fn spawn_camera_health_check(user_id: u64, camera_id: i64, config: Arc<AppConfig>) {
    crate::db::user::spawn_with_admission(async move {
        let Some(camera) = (match db::cameras::get_camera(camera_id, &config.db).await {
            Ok(camera) => camera,
            Err(error) => {
                log::warn!(
                    "Failed to load camera {} for health check: {}",
                    camera_id,
                    error
                );
                return;
            }
        }) else {
            return;
        };

        match crate::core::cameras::capture_snapshot(&camera).await {
            Ok(bytes) => {
                let _ = db::camera_health::mark_check_ok(camera.id, bytes.len() as i64, &config.db)
                    .await;
                let camera_id = camera.id.to_string();
                let _ = log_activity(
                    &config,
                    Some(user_id),
                    "camera",
                    "camera",
                    Some(&camera_id),
                    "health_check",
                    "ok",
                    Some(&camera.name),
                )
                .await;
            }
            Err(error) => {
                let busy = crate::core::cameras::is_capacity_error(&error);
                let error = error.to_string();
                if !busy {
                    let _ = db::camera_health::mark_error(camera.id, &error, &config.db).await;
                }
                let camera_id = camera.id.to_string();
                let _ = log_activity(
                    &config,
                    Some(user_id),
                    "camera",
                    "camera",
                    Some(&camera_id),
                    "health_check",
                    "error",
                    Some(&error),
                )
                .await;
            }
        }
    });
}

struct CameraDeliveryAccess {
    user_id: u64,
    camera_id: i64,
    generation: String,
    config: Arc<AppConfig>,
}

impl CameraDeliveryAccess {
    async fn new(
        chat_id: ChatId,
        user_id: u64,
        camera_id: i64,
        config: &Arc<AppConfig>,
    ) -> Result<Self> {
        anyhow::ensure!(
            chat_id.0 == user_id as i64,
            "Camera delivery requires a private chat"
        );
        let generation = db::admission_generation(user_id, &config.db)
            .await?
            .context("User admission revoked")?;
        let access = Self {
            user_id,
            camera_id,
            generation,
            config: config.clone(),
        };
        access.check().await?;
        Ok(access)
    }

    async fn check(&self) -> Result<()> {
        let allowed = db::cameras::get_accessible_camera(
            self.user_id,
            self.user_id == self.config.root_user,
            self.camera_id,
            &self.config.db,
        )
        .await?
        .is_some();
        anyhow::ensure!(
            allowed
                && db::admission_is_current(self.user_id, &self.generation, &self.config.db)
                    .await?,
            "Camera delivery access revoked"
        );
        Ok(())
    }
}

async fn send_camera_snapshot(
    bot: &Bot,
    chat_id: ChatId,
    user_id: u64,
    camera_id: i64,
    config: &Arc<AppConfig>,
) -> Result<()> {
    let access = CameraDeliveryAccess::new(chat_id, user_id, camera_id, config).await?;
    let Some(camera) = db::cameras::get_accessible_camera(
        user_id,
        config.root_user == user_id,
        camera_id,
        &config.db,
    )
    .await?
    else {
        bot.send_message(chat_id, "Недостаточно прав для просмотра камеры.")
            .await?;
        return Ok(());
    };

    access.check().await?;
    let bytes = match crate::core::cameras::capture_snapshot(&camera).await {
        Ok(bytes) => {
            let _ = db::camera_health::mark_snapshot_ok(camera.id, bytes.len() as i64, &config.db)
                .await;
            let camera_id = camera.id.to_string();
            let _ = log_activity(
                config,
                Some(user_id),
                "camera",
                "camera",
                Some(&camera_id),
                "snapshot_capture",
                "ok",
                Some(&camera.name),
            )
            .await;
            bytes
        }
        Err(error) => {
            let busy = crate::core::cameras::is_capacity_error(&error);
            let error = error.to_string();
            if !busy {
                let _ = db::camera_health::mark_error_kind(
                    camera.id,
                    db::camera_health::CameraHealthOperation::Snapshot,
                    &error,
                    &config.db,
                )
                .await;
            }
            let camera_id = camera.id.to_string();
            let _ = log_activity(
                config,
                Some(user_id),
                "camera",
                "camera",
                Some(&camera_id),
                "snapshot",
                "error",
                Some(&error),
            )
            .await;
            access.check().await?;
            bot.send_message(chat_id, format!("Не удалось получить снимок: {}", error))
                .await?;
            return Ok(());
        }
    };

    let bytes = match crate::core::cameras::validate_telegram_photo(bytes).await {
        Ok(bytes) => bytes,
        Err(error) => {
            access.check().await?;
            let reason = error.to_string();
            let _ = log_activity(
                config,
                Some(user_id),
                "camera",
                "camera",
                Some(&camera.id.to_string()),
                "snapshot_send",
                "error",
                Some(&reason),
            )
            .await;
            access.check().await?;
            bot.send_message(chat_id, format!("Не удалось отправить снимок: {reason}"))
                .await?;
            return Ok(());
        }
    };
    access.check().await?;
    match bot
        .send_photo(chat_id, InputFile::memory(bytes))
        .caption(format!("📸 {}", camera.name))
        .await
    {
        Ok(_) => {
            let camera_id = camera.id.to_string();
            let _ = log_activity(
                config,
                Some(user_id),
                "camera",
                "camera",
                Some(&camera_id),
                "snapshot_send",
                "ok",
                Some(&camera.name),
            )
            .await;
        }
        Err(error) => {
            let camera_id = camera.id.to_string();
            let error_text = error.to_string();
            let _ = log_activity(
                config,
                Some(user_id),
                "camera",
                "camera",
                Some(&camera_id),
                "snapshot_send",
                "error",
                Some(&error_text),
            )
            .await;
            return Err(error.into());
        }
    }

    Ok(())
}

async fn send_camera_clip(
    bot: &Bot,
    chat_id: ChatId,
    user_id: u64,
    camera_id: i64,
    seconds: u32,
    config: &Arc<AppConfig>,
    access: &CameraDeliveryAccess,
) -> Result<VideoOutcome> {
    access.check().await?;
    let Some(camera) = db::cameras::get_accessible_camera(
        user_id,
        config.root_user == user_id,
        camera_id,
        &config.db,
    )
    .await?
    else {
        bot.send_message(chat_id, "Недостаточно прав для просмотра камеры.")
            .await?;
        return Ok(VideoOutcome::reported_failure());
    };

    let seconds = seconds.clamp(1, 120);
    let status = bot
        .send_message(
            chat_id,
            format!("Готовлю видео {}с с камеры «{}»...", seconds, camera.name),
        )
        .await?;

    access.check().await?;
    let capture_result = match capture_clip_from_pre_roll(config, camera.id, seconds).await {
        Some(Ok(file)) => Ok(file),
        Some(Err(error)) => {
            log::debug!(
                "Pre-roll clip fast path failed, falling back to live capture: camera={}, seconds={}, error={:#}",
                camera.id,
                seconds,
                error
            );
            access.check().await?;
            crate::core::cameras::capture_clip(&camera, seconds).await
        }
        None => crate::core::cameras::capture_clip(&camera, seconds).await,
    };

    let media = match capture_result {
        Ok((media, size)) => {
            let _ = db::camera_health::mark_clip_ok(camera.id, size as i64, &config.db).await;
            let camera_id = camera.id.to_string();
            let message = format!("{}с · {}", seconds, camera.name);
            let _ = log_activity(
                config,
                Some(user_id),
                "camera",
                "camera",
                Some(&camera_id),
                "clip_capture",
                "ok",
                Some(&message),
            )
            .await;
            media
        }
        Err(error) => {
            let busy = crate::core::cameras::is_capacity_error(&error);
            let error = error.to_string();
            if !busy {
                let _ = db::camera_health::mark_error_kind(
                    camera.id,
                    db::camera_health::CameraHealthOperation::Clip,
                    &error,
                    &config.db,
                )
                .await;
            }
            let camera_id = camera.id.to_string();
            let _ = log_activity(
                config,
                Some(user_id),
                "camera",
                "camera",
                Some(&camera_id),
                "clip",
                "error",
                Some(&error),
            )
            .await;
            access.check().await?;
            bot.edit_message_text(
                chat_id,
                status.id,
                format!("Не удалось записать видео: {}", error),
            )
            .await?;
            return Ok(VideoOutcome::reported_failure());
        }
    };

    access.check().await?;
    let send_result = send_manual_camera_video(
        bot,
        chat_id,
        media,
        &format!("🎞 {} · {}с", camera.name, seconds),
        seconds,
        access,
    )
    .await;
    let _ = bot.delete_message(chat_id, status.id).await;

    let outcome = match send_result {
        Ok(true) => {
            let camera_id = camera.id.to_string();
            let message = format!("{}с · {}", seconds, camera.name);
            let _ = log_activity(
                config,
                Some(user_id),
                "camera",
                "camera",
                Some(&camera_id),
                "clip_send",
                "ok",
                Some(&message),
            )
            .await;
            VideoOutcome::sent()
        }
        Ok(false) => {
            let camera_id = camera.id.to_string();
            let _ = log_activity(
                config,
                Some(user_id),
                "camera",
                "camera",
                Some(&camera_id),
                "clip_send",
                "error",
                Some("Video could not fit the Telegram upload limit"),
            )
            .await;
            VideoOutcome::reported_failure()
        }
        Err(error) => {
            let camera_id = camera.id.to_string();
            let error_text = error.to_string();
            let _ = log_activity(
                config,
                Some(user_id),
                "camera",
                "camera",
                Some(&camera_id),
                "clip_send",
                "error",
                Some(&error_text),
            )
            .await;
            return Err(error);
        }
    };

    Ok(outcome)
}

async fn send_manual_camera_video(
    bot: &Bot,
    chat_id: ChatId,
    owner: crate::core::cameras::TemporaryMedia,
    caption: &str,
    seconds: u32,
    access: &CameraDeliveryAccess,
) -> Result<bool> {
    use crate::core::camera_recording::ManualArchiveOutcome;

    access.check().await?;
    let archived = crate::core::camera_recording::archive_manual_clip(
        access.config.clone(),
        access.camera_id,
        access.user_id,
        seconds,
        owner.clone(),
    )
    .await;
    let lang = db::get_user_language(access.user_id, &access.config.db)
        .await
        .ok()
        .flatten()
        .unwrap_or(access.config.default_language);
    let caption = match archived {
        Ok(ManualArchiveOutcome::Saved) => format!(
            "{caption}\n📁 {}",
            if lang == crate::i18n::Language::En {
                "Saved to archive"
            } else {
                "Сохранено в архив"
            }
        ),
        Ok(ManualArchiveOutcome::Pending) => format!(
            "{caption}\n⏳ {}",
            if lang == crate::i18n::Language::En {
                "Archive save is waiting for storage to recover."
            } else {
                "Сохранение в архив ожидает восстановления хранилища."
            }
        ),
        Ok(ManualArchiveOutcome::Busy) => format!(
            "{caption}\n⚠️ {}",
            if lang == crate::i18n::Language::En {
                "The archive is busy. Try again later."
            } else {
                "Архив занят. Попробуйте позже."
            }
        ),
        Ok(ManualArchiveOutcome::Disabled) => caption.to_owned(),
        Err(error) => {
            log::warn!(
                "Manual video archive failed: camera={}, error={:#}",
                access.camera_id,
                error
            );
            format!(
                "{caption}\n⚠️ {}",
                if lang == crate::i18n::Language::En {
                    "Could not save to archive. Check storage."
                } else {
                    "Не удалось сохранить в архив. Проверьте хранилище."
                }
            )
        }
    };
    send_camera_video_file(
        bot,
        chat_id,
        VideoSource::Temporary(owner),
        &caption,
        None,
        access,
    )
    .await
}

async fn capture_clip_from_pre_roll(
    config: &Arc<AppConfig>,
    camera_id: i64,
    seconds: u32,
) -> Option<Result<(crate::core::cameras::TemporaryMedia, u64)>> {
    let window_seconds = config
        .camera_pre_roll_registry
        .ready_window_seconds(camera_id)?;
    if seconds == 0 || seconds > window_seconds {
        return None;
    }

    tokio::time::sleep(StdDuration::from_secs(u64::from(seconds))).await;
    let end_at = Utc::now();
    let owner = match crate::core::cameras::TemporaryMedia::new() {
        Ok(owner) => owner,
        Err(error) => return Some(Err(error)),
    };
    let tmp_path = owner.path();
    Some(
        async {
            config
                .camera_pre_roll_registry
                .write_to_file(
                    camera_id,
                    seconds,
                    end_at,
                    end_at,
                    tmp_path.clone(),
                    Some(owner.clone()),
                )
                .await?;
            let size = tokio::fs::metadata(&tmp_path)
                .await
                .with_context(|| format!("failed to inspect pre-roll clip {}", tmp_path.display()))?
                .len();
            anyhow::ensure!(size > 0, "pre-roll clip is empty");
            Ok((owner, size))
        }
        .await,
    )
}

#[allow(clippy::too_many_arguments)]
async fn log_activity(
    config: &Arc<AppConfig>,
    user_id: Option<u64>,
    kind: &str,
    entity_type: &str,
    entity_id: Option<&str>,
    action: &str,
    status: &str,
    message: Option<&str>,
) -> Result<()> {
    db::activity_log::log(
        db::activity_log::NewActivity {
            user_id,
            kind,
            entity_type,
            entity_id,
            action,
            status,
            message,
        },
        &config.db,
    )
    .await?;
    Ok(())
}

async fn send_recording_segment(
    bot: &Bot,
    chat_id: ChatId,
    session_id: i64,
    segment_id: i64,
    access: &CameraDeliveryAccess,
) -> Result<VideoOutcome> {
    let user_id = access.user_id;
    let camera_id = access.camera_id;
    let config = &access.config;
    access.check().await?;
    ensure_recording_access(bot, chat_id, user_id, camera_id, config).await?;

    let Some(segment) = db::camera_recording_segments::get_segment(segment_id, &config.db).await?
    else {
        bot.send_message(chat_id, "Файл записи не найден.").await?;
        return Ok(VideoOutcome::reported_failure());
    };

    if segment.session_id != session_id
        || segment.camera_id != camera_id
        || segment.status != "ready"
    {
        bot.send_message(chat_id, "Эта часть записи еще не готова.")
            .await?;
        return Ok(VideoOutcome::reported_failure());
    }

    let Some(path) = segment.file_path.as_deref() else {
        bot.send_message(chat_id, "Файл записи отсутствует.")
            .await?;
        return Ok(VideoOutcome::reported_failure());
    };

    let Some(source) = open_archive_video(access, &segment, path).await? else {
        bot.send_message(
            chat_id,
            "Файл записи недоступен на диске. Проверьте папку хранения записей и логи сервиса.",
        )
        .await?;
        return Ok(VideoOutcome::reported_failure());
    };
    let thumbnail = recording_video_thumbnail(config, path).await;
    let sent = send_camera_video_file(
        bot,
        chat_id,
        source,
        &format!("🎞 Часть {}", segment.segment_index),
        thumbnail,
        access,
    )
    .await?;

    Ok(if sent {
        VideoOutcome::sent()
    } else {
        VideoOutcome::reported_failure()
    })
}

async fn open_archive_video(
    access: &CameraDeliveryAccess,
    segment: &db::camera_recording_segments::RecordingSegment,
    path: &str,
) -> Result<Option<VideoSource>> {
    access.check().await?;
    let Some(lease) = ArchiveReadLease::begin(
        &access.config.db,
        access.camera_id,
        segment.session_id,
        segment.id,
        path,
    )
    .await?
    else {
        return Ok(None);
    };
    match crate::core::camera_recording::recording_file_info(&access.config, path).await {
        Ok((path, _)) => Ok(Some(VideoSource::Archive {
            path,
            _lease: lease,
        })),
        Err(error) => {
            log::warn!(
                "Recording segment file is unavailable before send: user={}, camera={}, session={}, segment={}, path={}, error={:#}",
                access.user_id,
                access.camera_id,
                segment.session_id,
                segment.id,
                path,
                error
            );
            Ok(None)
        }
    }
}

async fn send_recording_all(
    bot: &Bot,
    chat_id: ChatId,
    session_id: i64,
    access: &CameraDeliveryAccess,
) -> Result<VideoOutcome> {
    let user_id = access.user_id;
    let camera_id = access.camera_id;
    let config = &access.config;
    access.check().await?;
    ensure_recording_access(bot, chat_id, user_id, camera_id, config).await?;

    let Some(session) = db::camera_recording_sessions::get_session(session_id, &config.db).await?
    else {
        bot.send_message(chat_id, "Запись не найдена.").await?;
        return Ok(VideoOutcome::reported_failure());
    };
    if session.camera_id != camera_id {
        bot.send_message(chat_id, "Недостаточно прав для просмотра записи.")
            .await?;
        return Ok(VideoOutcome::reported_failure());
    }

    let Some(batch) =
        crate::core::camera_recording::ArchiveReadBatch::begin(&config.db, camera_id, session_id)
            .await?
    else {
        bot.send_message(chat_id, "Готовых частей записи нет.")
            .await?;
        return Ok(VideoOutcome::reported_failure());
    };

    let mut outcome = VideoOutcome::default();
    let mut missing_files = 0;
    let mut reported_failures = 0;
    let file_count = batch.parts().len();
    for (index, part) in batch.parts().iter().enumerate() {
        let result = async {
            access.check().await?;
            let Some((source, path)) = batch.open_part(config, index).await else {
                return Ok(None);
            };
            let thumbnail = recording_video_thumbnail(config, path).await;
            send_camera_video_file(
                bot,
                chat_id,
                source,
                &format!("🎞 Часть {}", part.segment_index),
                thumbnail,
                access,
            )
            .await
            .map(Some)
        }
        .await;
        match result {
            Ok(Some(true)) => outcome.sent += 1,
            Ok(Some(false)) => {
                outcome.failed += 1;
                reported_failures += 1;
            }
            Ok(None) => {
                outcome.failed += 1;
                missing_files += 1;
            }
            Err(error) => {
                outcome.failed += file_count - index;
                outcome.uncertain = error.is::<UploadUncertain>();
                return Ok(outcome);
            }
        }
    }

    if missing_files > 0 && access.check().await.is_ok() {
        let notice = if missing_files == file_count {
            "Файлы записи недоступны на диске. Проверьте папку хранения записей и логи сервиса."
                .to_owned()
        } else {
            format!(
                "Часть файлов записи недоступна на диске: {}.",
                missing_files
            )
        };
        if bot.send_message(chat_id, notice).await.is_ok() {
            reported_failures += missing_files;
        }
    }
    outcome.reported_in_chat = outcome.sent == 0 && reported_failures == outcome.failed;
    Ok(outcome)
}

async fn send_video_upload_problem(
    bot: &Bot,
    chat_id: ChatId,
    access: &CameraDeliveryAccess,
    ru: &str,
    en: &str,
) -> Result<bool> {
    let lang = db::get_user_language(access.user_id, &access.config.db)
        .await?
        .unwrap_or(access.config.default_language);
    access.check().await?;
    bot.send_message(chat_id, super::personal::words(lang, ru, en))
        .await?;
    Ok(false)
}

async fn send_camera_video_file(
    bot: &Bot,
    chat_id: ChatId,
    source: VideoSource,
    caption: &str,
    thumbnail: Option<Vec<u8>>,
    access: &CameraDeliveryAccess,
) -> Result<bool> {
    access.check().await?;
    let path = source.path();
    let metadata = match tokio::fs::metadata(&path).await {
        Ok(metadata) => metadata,
        Err(error) => {
            log::warn!(
                "Recording file disappeared before Telegram send: path={}, error={}",
                path.display(),
                error
            );
            bot.send_message(
                chat_id,
                "Файл записи недоступен на диске. Проверьте папку хранения записей и логи сервиса.",
            )
            .await?;
            return Ok(false);
        }
    };
    if !metadata.is_file() {
        log::warn!("Recording send path is not a file: path={}", path.display());
        bot.send_message(
            chat_id,
            "Файл записи недоступен на диске. Проверьте папку хранения записей и логи сервиса.",
        )
        .await?;
        return Ok(false);
    }

    let size = metadata.len();
    if size == 0 {
        log::warn!("Recording send file is empty: path={}", path.display());
        bot.send_message(
            chat_id,
            "Файл записи пустой. Проверьте поток камеры и логи сервиса.",
        )
        .await?;
        return Ok(false);
    }
    let (send_path, send_size, media_owner) = if size > TELEGRAM_STANDARD_UPLOAD_LIMIT_BYTES {
        match prepare_telegram_compressed_video(source.clone()).await {
            Ok(Some((owner, size))) => (owner.path(), size, Some(owner)),
            Ok(None) => (path.clone(), size, None),
            Err(error) => {
                let diagnostic = crate::core::cameras::sanitize_camera_error(&error)
                    .replace(path.to_string_lossy().as_ref(), "[recording]");
                log::warn!("operation=recording_upload camera={} stage=compression result=failed reason={}", access.camera_id, db::sanitize_error(&diagnostic));
                return send_video_upload_problem(
                    bot, chat_id, access,
                    "Не удалось подготовить запись для отправки. Выберите более короткую часть или обратитесь к администратору.",
                    "Could not prepare the recording for upload. Choose a shorter part or contact the administrator.",
                ).await;
            }
        }
    } else {
        (path.to_path_buf(), size, None)
    };

    if send_size > TELEGRAM_STANDARD_UPLOAD_LIMIT_BYTES {
        log::info!(
            "operation=recording_upload camera={} result=above_telegram_limit size={send_size}",
            access.camera_id
        );
        return send_video_upload_problem(
            bot,
            chat_id,
            access,
            "Запись превышает лимит Telegram в 50 МБ. Выберите более короткую часть записи.",
            "The recording exceeds Telegram's 50 MB limit. Choose a shorter part of the recording.",
        )
        .await;
    }

    let caption = if media_owner.is_some() {
        format!(
            "{} · сжато до {}",
            caption,
            crate::bot::format::decimal_mb(send_size)
        )
    } else {
        caption.to_string()
    };
    let request = bot
        .send_video(chat_id, InputFile::file(send_path))
        .caption(caption)
        .supports_streaming(true);
    let request = if let Some(thumbnail) = thumbnail {
        request.thumbnail(InputFile::memory(thumbnail))
    } else {
        request
    };
    access.check().await?;
    let sent = request.await.map_err(|error| match error {
        RequestError::Network(_) | RequestError::InvalidJson { .. } | RequestError::Io(_) => {
            anyhow::Error::new(UploadUncertain)
        }
        other => anyhow::Error::new(other),
    })?;
    super::utils::spawn_delayed_delete(
        bot.clone(),
        chat_id,
        sent.id,
        access.config.delete_notification_messages_timeout_s,
    );
    drop(media_owner);
    drop(source);

    Ok(true)
}

async fn recording_video_thumbnail(config: &Arc<AppConfig>, file_path: &str) -> Option<Vec<u8>> {
    match crate::core::camera_recording::recording_thumbnail(config, file_path).await {
        Ok(bytes) => Some(bytes),
        Err(error) => {
            log::debug!(
                "Recording thumbnail unavailable: path={}, error={:#}",
                file_path,
                error
            );
            None
        }
    }
}

async fn prepare_telegram_compressed_video(
    source: VideoSource,
) -> Result<Option<(crate::core::cameras::TemporaryMedia, u64)>> {
    let owner = crate::core::cameras::TemporaryMedia::new()?;
    crate::core::cameras::compress_clip_for_telegram(
        source,
        owner.clone(),
        TELEGRAM_STANDARD_UPLOAD_LIMIT_BYTES,
    )
    .await?;
    let size = tokio::fs::metadata(owner.path()).await?.len();
    if is_usable_telegram_compressed_video(size) {
        Ok(Some((owner, size)))
    } else if size < TELEGRAM_MIN_COMPRESSED_VIDEO_BYTES {
        anyhow::bail!(
            "Сжатая копия получилась слишком маленькой: {}",
            crate::bot::format::decimal_mb(size)
        );
    } else {
        Ok(None)
    }
}

fn is_usable_telegram_compressed_video(bytes: u64) -> bool {
    (TELEGRAM_MIN_COMPRESSED_VIDEO_BYTES..=TELEGRAM_STANDARD_UPLOAD_LIMIT_BYTES).contains(&bytes)
}

async fn ensure_recording_access(
    bot: &Bot,
    chat_id: ChatId,
    user_id: u64,
    camera_id: i64,
    config: &Arc<AppConfig>,
) -> Result<()> {
    if db::cameras::get_accessible_camera(
        user_id,
        config.root_user == user_id,
        camera_id,
        &config.db,
    )
    .await?
    .is_none()
    {
        bot.send_message(chat_id, "Недостаточно прав для просмотра записи.")
            .await?;
        anyhow::bail!("recording access denied");
    }

    Ok(())
}

/// Перерисовка после завершения ввода; защита открытой формы относится
/// к фоновому refresh_current_view, а не к переходу после dialog.exit().
pub async fn render_current_view(
    bot: &Bot,
    config: &Arc<AppConfig>,
    user_id: u64,
    chat_id: ChatId,
    message_id: MessageId,
    context: &str,
) -> Result<()> {
    let decoded = Payload::from_string(context).context("Context decoding failed")?;
    if matches!(
        decoded,
        Payload::Settings(crate::bot::router::SettingsPayload::EditName { .. })
            | Payload::AdminSettings(crate::bot::router::SettingsPayload::EditName { .. })
    ) {
        return Ok(());
    }
    let payload = decoded.for_refresh();
    let token = config.begin_view_update(user_id);
    let result = async {
        let view = tokio::select! {
            biased;
            _ = token.cancelled() => return Ok(()),
            result = router(payload, user_id, config.clone()) => result?,
        };
        update_view_cancellable(
            bot,
            chat_id,
            message_id,
            user_id,
            view,
            config.clone(),
            Some(&token),
        )
        .await
    }
    .await;
    config.finish_view_update(user_id, &token);
    result
}

/// Background refresh edits the current message or replaces an obsolete message format.
pub async fn refresh_current_view(
    bot: &Bot,
    config: &Arc<AppConfig>,
    user_id: u64,
    chat_id: ChatId,
    message_id: MessageId,
    context: &str,
) -> Result<()> {
    refresh_queued_view(bot, config, user_id, chat_id, message_id, context)
        .await
        .map(|_| ())
}

pub(crate) enum RefreshDisposition {
    Complete,
    Deferred,
}

pub(crate) async fn refresh_queued_view(
    bot: &Bot,
    config: &Arc<AppConfig>,
    user_id: u64,
    chat_id: ChatId,
    message_id: MessageId,
    context: &str,
) -> Result<RefreshDisposition> {
    let Some(update) = TrackedViewUpdate::try_background(config, user_id) else {
        return Ok(RefreshDisposition::Deferred);
    };
    let result = refresh_current_view_inner(
        bot,
        config,
        user_id,
        chat_id,
        message_id,
        context,
        &update.token,
    )
    .await;
    let retry = !update.token.is_cancelled()
        && is_current_session(config, user_id, message_id, context)
        && ui_refresh_is_blocked(config, user_id);
    drop(update);
    if retry {
        crate::core::enqueue_view_refresh(config, user_id, message_id, context).await?;
    }
    result
}

async fn refresh_current_view_inner(
    bot: &Bot,
    config: &Arc<AppConfig>,
    user_id: u64,
    chat_id: ChatId,
    message_id: MessageId,
    context: &str,
    token: &tokio_util::sync::CancellationToken,
) -> Result<RefreshDisposition> {
    if message_id.0 <= 0 || !is_current_session(config, user_id, message_id, context) {
        log::debug!(
            "Skip stale refresh before render for user {} context {}",
            user_id,
            context
        );
        return Ok(RefreshDisposition::Complete);
    }
    if ui_refresh_is_blocked(config, user_id) {
        return Ok(RefreshDisposition::Complete);
    }

    let current_mode = config.sessions.get(&user_id).map(|s| s.ui_message_mode);
    if current_mode == Some(UiMessageMode::Html)
        && super::html_ui::widget_page_sync_pending(config, user_id, message_id)
    {
        let ui_lock = config.ui_lock_for(user_id);
        let _guard = tokio::select! {
            biased;
            _ = token.cancelled() => return Ok(RefreshDisposition::Deferred),
            guard = ui_lock.lock() => guard,
        };
        if !is_current_session(config, user_id, message_id, context) {
            return Ok(RefreshDisposition::Complete);
        }
        let result = super::html_ui::sync_widget_page(
            bot,
            config,
            user_id,
            chat_id,
            message_id,
            Some(token),
        )
        .await;
        if token.is_cancelled() {
            return Ok(RefreshDisposition::Deferred);
        }
        result?;
        if ui_refresh_is_blocked(config, user_id) {
            return Ok(RefreshDisposition::Complete);
        }
    }
    let replace_restored_view = current_mode == Some(UiMessageMode::Unknown)
        || (current_mode == Some(UiMessageMode::Html)
            && (!config.html_ui.has_message(user_id, message_id.0)
                || !super::html_ui::preferred(config, user_id).await));
    if !replace_restored_view
        && (config.html_ui.input_is_open(user_id, message_id.0)
            || config.published_form_is_current(user_id))
    {
        return Ok(RefreshDisposition::Complete);
    }
    let decoded = match Payload::from_string(context) {
        Ok(payload) => payload,
        Err(_) if replace_restored_view => Payload::Home,
        Err(error) => return Err(error).context("Context decoding failed"),
    };
    if !replace_restored_view
        && matches!(
            decoded,
            Payload::Settings(crate::bot::router::SettingsPayload::EditName { .. })
                | Payload::AdminSettings(crate::bot::router::SettingsPayload::EditName { .. })
        )
    {
        return Ok(RefreshDisposition::Complete);
    }
    let payload = if replace_restored_view {
        let payload = mode_switch_payload(decoded);
        if payload.is_navigation_view() || payload.is_device_view() || payload.is_chart_navigation()
        {
            payload
        } else {
            Payload::Home
        }
    } else {
        decoded.for_refresh()
    };
    // Graphs are refreshed by their controls. Re-uploading them on every heartbeat
    // competes with navigation for Telegram's edit quota.
    if !replace_restored_view {
        if payload.is_chart_navigation() {
            return Ok(RefreshDisposition::Complete);
        }
        if let Payload::TextPage { screen, .. } = &payload {
            if !super::text_pages::is_home_page(*screen, user_id, config).await? {
                return Ok(RefreshDisposition::Complete);
            }
        }
    }
    {
        let Some(mut session) = config.sessions.get_mut(&user_id) else {
            return Ok(RefreshDisposition::Complete);
        };
        if session.last_menu_id != message_id.0 || session.current_context != context {
            return Ok(RefreshDisposition::Complete);
        }
        if token.is_cancelled() {
            return Ok(RefreshDisposition::Deferred);
        }
        session.last_ui_refresh_at = Some(chrono::Utc::now());
    }
    let mut view = tokio::select! {
        biased;
        _ = token.cancelled() => return Ok(RefreshDisposition::Deferred),
        result = router(payload, user_id, config.clone()) => result?,
    };
    if view.next_state.is_some() {
        return Ok(RefreshDisposition::Complete);
    }
    let Some(generation) = view_admission(&view, config, user_id, chat_id).await? else {
        return Ok(RefreshDisposition::Complete);
    };
    view.admission_generation = Some(generation.clone());
    let ui_lock = config.ui_lock_for(user_id);
    let _guard = tokio::select! {
        biased;
        _ = token.cancelled() => return Ok(RefreshDisposition::Deferred),
        guard = ui_lock.lock() => guard,
    };

    if token.is_cancelled() {
        return Ok(RefreshDisposition::Deferred);
    }
    if !is_current_session(config, user_id, message_id, context) {
        log::debug!(
            "Skip stale refresh before edit for user {} context {}",
            user_id,
            context
        );
        return Ok(RefreshDisposition::Complete);
    }
    if ui_refresh_is_blocked(config, user_id)
        || (!replace_restored_view
            && (config.html_ui.input_is_open(user_id, message_id.0)
                || config.published_form_is_current(user_id)))
    {
        return Ok(RefreshDisposition::Complete);
    }

    if replace_restored_view {
        let result = reanchor_view_cancellable(
            bot,
            (chat_id, message_id),
            user_id,
            view,
            config.clone(),
            Some(token),
            NewViewMode::Preferred,
        )
        .await;
        match result {
            Ok(true) => reset_view_dialogue(config, user_id, &generation, token).await?,
            Ok(false) if token.is_cancelled() => return Ok(RefreshDisposition::Deferred),
            Ok(false) => {}
            Err(error) => {
                handle_live_refresh_error(config, user_id, Err(error))?;
                if token.is_cancelled() {
                    return Ok(RefreshDisposition::Deferred);
                }
            }
        }
        return Ok(RefreshDisposition::Complete);
    }

    let mut edited = Cow::Borrowed(&view);
    let result = edit_existing_view(
        bot,
        config,
        user_id,
        chat_id,
        message_id,
        &mut edited,
        DeliveryContext::Background(token),
    )
    .await;
    if token.is_cancelled() && !matches!(result, Ok(EditViewResult::ReplacedHtml(_))) {
        // Telegram may already have applied the edit; the UI lock keeps a newer
        // screen from being sent until this response is resolved. Never commit
        // the old context or recreate a missing message after cancellation.
        if let Some(RequestError::RetryAfter(retry_after)) =
            result.as_ref().err().and_then(|error| error.downcast_ref())
        {
            block_user_ui_refresh(config, user_id, retry_after.chrono_duration());
        }
        return Ok(RefreshDisposition::Deferred);
    }
    let result = match result {
        Ok(EditViewResult::Updated(mode)) => {
            crate::core::update_user_state_for_admission(
                config,
                user_id,
                message_id.0,
                &edited.payload.to_string(),
                mode,
                &generation,
            )
            .await;
            Ok(())
        }
        Ok(EditViewResult::NotModified | EditViewResult::UnchangedAtTelegram(_)) => Ok(()),
        Ok(EditViewResult::ReplacedHtml(new_message)) => {
            if commit_new_html_view(
                bot,
                config,
                chat_id,
                user_id,
                new_message,
                view,
                Some(token),
            )
            .await?
            {
                delete_old_view(bot, chat_id, message_id, new_message);
            }
            Ok(())
        }
        Ok(status @ (EditViewResult::ModeChanged | EditViewResult::ClassicFallback)) => {
            reanchor_view_cancellable(
                bot,
                (chat_id, message_id),
                user_id,
                view,
                config.clone(),
                Some(token),
                status.replacement_mode(),
            )
            .await
            .map(|_| ())
        }
        Ok(EditViewResult::MessageMissing) => {
            log::warn!(
                "Live refresh target message is missing for user {}. Clearing session.",
                user_id
            );
            clear_ghost_session(config, user_id).await;
            Ok(())
        }
        Err(error) if matches!(error.downcast_ref(), Some(RequestError::RetryAfter(_))) => {
            Err(error)
        }
        Err(e) => {
            if let Some(error) = e.downcast_ref::<RequestError>() {
                log_telegram_refresh_error("Live refresh", user_id, error);
            } else {
                return Err(e);
            }
            reanchor_view_cancellable(
                bot,
                (chat_id, message_id),
                user_id,
                view,
                config.clone(),
                Some(token),
                NewViewMode::Preferred,
            )
            .await
            .map(|_| ())
        }
    };
    handle_live_refresh_error(config, user_id, result).map(|_| {
        if token.is_cancelled() {
            RefreshDisposition::Deferred
        } else {
            RefreshDisposition::Complete
        }
    })
}

fn handle_live_refresh_error(
    config: &Arc<AppConfig>,
    user_id: u64,
    result: Result<()>,
) -> Result<()> {
    let Err(error) = &result else {
        return result;
    };
    if let Some(RequestError::RetryAfter(retry_after)) = error.downcast_ref::<RequestError>() {
        let blocked_until = block_user_ui_refresh(config, user_id, retry_after.chrono_duration());
        log_telegram_retry_after(
            "Live refresh",
            user_id,
            retry_after.seconds(),
            blocked_until,
        );
        return Ok(());
    }
    result
}

pub(super) async fn reset_view_dialogue(
    config: &AppConfig,
    user_id: u64,
    generation: &str,
    token: &tokio_util::sync::CancellationToken,
) -> Result<()> {
    let _lifecycle = config.admission_lifecycle.lock().await;
    if !db::user::admission_is_current(user_id, generation, &config.db).await?
        || token.is_cancelled()
    {
        return Ok(());
    }
    let dialogue = config
        .active_dialogues
        .get(&user_id)
        .map(|entry| entry.clone());
    config.clear_form_binding(user_id);
    if let Some(dialogue) = dialogue {
        dialogue.reset().await?;
    }
    if let Some(mut session) = config.sessions.get_mut(&user_id) {
        session.recording_rule_wizard = None;
    }
    Ok(())
}

pub(super) async fn close_input_form(
    config: &Arc<AppConfig>,
    user_id: u64,
    dialogue: &MyDialogue,
) -> Result<()> {
    let _lifecycle = config.admission_lifecycle.lock().await;
    if db::admission_generation(user_id, &config.db)
        .await?
        .is_some()
    {
        config.clear_form_binding(user_id);
        if dialogue.get().await?.is_some() {
            dialogue.exit().await?;
        }
    }
    Ok(())
}

/// A Telegram request can change a screen even when its response is lost.
/// Remember the exact form that was current before sending the request.
pub(super) struct FormDelivery<'a> {
    config: &'a AppConfig,
    user: u64,
    generation: &'a str,
    original: Option<Arc<FormAnchor>>,
}

impl<'a> FormDelivery<'a> {
    pub(super) fn capture(
        config: &'a AppConfig,
        user: u64,
        generation: &'a str,
        message: Option<MessageId>,
    ) -> Self {
        let original = config
            .dialogue_generations
            .get(&user)
            .filter(|admission| admission.generation == generation)
            .and_then(|admission| admission.form.clone())
            .filter(|form| {
                message.is_none_or(|message| form.message == message.0)
                    && is_current_session(config, user, MessageId(form.message), &form.context)
            });
        Self {
            config,
            user,
            generation,
            original,
        }
    }

    async fn observe<T>(self, outcome: &Result<T, RequestError>) {
        if outcome
            .as_ref()
            .err()
            .is_none_or(telegram_may_have_changed_view)
        {
            self.invalidate().await;
        }
    }

    pub(super) async fn invalidate(self) {
        let Some(original) = &self.original else {
            return;
        };
        let _lifecycle = self.config.admission_lifecycle.lock().await;
        if !self.detach_input(original) {
            return;
        }
        let dialogue = self
            .config
            .active_dialogues
            .get(&self.user)
            .map(|entry| entry.clone());
        if let Some(dialogue) = dialogue {
            if let Err(error) = dialogue.exit().await {
                log::warn!(
                    "Could not close the previous input for user {}: {error}",
                    self.user
                );
            }
        }
    }

    async fn cancel_input(self, dialogue: &MyDialogue) -> Result<Option<State>> {
        let Some(original) = &self.original else {
            return Ok(Some(State::Idle));
        };
        let _lifecycle = self.config.admission_lifecycle.lock().await;
        if !self.detach_input(original) {
            return Ok(None);
        }
        // Hold the original input state for the back route. The binding is
        // already detached even if dialogue storage cannot be read or cleared.
        let state = dialogue.get().await?;
        if state.is_some() {
            dialogue.exit().await?;
        }
        Ok(Some(state.unwrap_or_default()))
    }

    // Both callers hold admission_lifecycle while detaching and clearing state.
    fn detach_input(&self, original: &Arc<FormAnchor>) -> bool {
        let Some(mut admission) = self.config.dialogue_generations.get_mut(&self.user) else {
            return false;
        };
        if admission.generation != self.generation
            || !admission
                .form
                .as_ref()
                .is_some_and(|form| Arc::ptr_eq(form, original))
        {
            return false;
        }
        admission.form = None;
        admission.input_suspended = true;
        true
    }
}

pub(super) fn telegram_may_have_changed_view(error: &RequestError) -> bool {
    use teloxide::ApiError;
    match error {
        RequestError::Api(
            ApiError::MessageNotModified
            | ApiError::MessageToEditNotFound
            | ApiError::MessageToDeleteNotFound
            | ApiError::MessageIdInvalid,
        ) => true,
        // Teloxide discards the response's error code. An unknown error
        // description does not prove a rejection unless it identifies one.
        RequestError::Api(ApiError::Unknown(description)) => {
            !["Bad Request:", "Forbidden:", "Too Many Requests:"]
                .iter()
                .any(|prefix| description.starts_with(prefix))
        }
        RequestError::Api(_) | RequestError::RetryAfter(_) | RequestError::MigrateToChatId(_) => {
            false
        }
        RequestError::Network(_) | RequestError::InvalidJson { .. } | RequestError::Io(_) => true,
    }
}

/// Called only after Telegram confirms delivery and the session is committed.
/// The delivery holds ui_lock through publication of the corresponding input.
async fn publish_form(
    config: &Arc<AppConfig>,
    user_id: u64,
    message_id: MessageId,
    context: &str,
    generation: &str,
    state: Option<State>,
    cancellation: Option<&tokio_util::sync::CancellationToken>,
) -> Result<()> {
    let Some(dialogue) = config
        .active_dialogues
        .get(&user_id)
        .map(|entry| entry.clone())
    else {
        return Ok(());
    };
    if state.is_none()
        && !config
            .dialogue_generations
            .get(&user_id)
            .is_some_and(|entry| {
                entry.form.is_some() || entry.input_suspended || entry.has_pending_form_opening()
            })
    {
        return Ok(());
    }
    let _lifecycle = config.admission_lifecycle.lock().await;
    if cancellation.is_some_and(|token| token.is_cancelled())
        || !is_current_session(config, user_id, message_id, context)
        || !db::user::admission_is_current(user_id, generation, &config.db).await?
    {
        return Ok(());
    }
    if cancellation.is_some_and(|token| token.is_cancelled()) {
        return Ok(());
    }
    if let Some(state) = state {
        dialogue.update(state).await?;
        let mut admission = config
            .dialogue_generations
            .entry(user_id)
            .or_insert_with(|| DialogueAdmission::new(generation.to_owned()));
        if admission.generation != generation {
            *admission = DialogueAdmission::new(generation.to_owned());
        }
        admission.form = Some(Arc::new(FormAnchor::new(message_id.0, context.to_owned())));
        admission.finish_form_opening();
        admission.input_suspended = false;
    } else {
        let closes_input = config
            .dialogue_generations
            .get(&user_id)
            .is_some_and(|entry| entry.form.is_some() || entry.input_suspended);
        if closes_input && dialogue.get().await?.is_some() {
            dialogue.exit().await?;
        }
        if let Some(mut admission) = config.dialogue_generations.get_mut(&user_id) {
            admission.form = None;
            admission.finish_form_opening();
            admission.input_suspended = false;
        }
    }
    Ok(())
}

#[cfg(test)]
pub async fn update_view(
    bot: &Bot,
    chat_id: ChatId,
    message_id: MessageId,
    user_id: u64,
    view: View,
    config: Arc<AppConfig>,
) -> anyhow::Result<()> {
    let token = config.begin_view_update(user_id);
    let result = update_view_cancellable(
        bot,
        chat_id,
        message_id,
        user_id,
        view,
        config.clone(),
        Some(&token),
    )
    .await;
    config.finish_view_update(user_id, &token);
    result
}

pub(crate) async fn update_view_cancellable(
    bot: &Bot,
    chat_id: ChatId,
    message_id: MessageId,
    user_id: u64,
    view: View,
    config: Arc<AppConfig>,
    cancellation: Option<&tokio_util::sync::CancellationToken>,
) -> anyhow::Result<()> {
    update_view_observed(
        bot,
        chat_id,
        message_id,
        user_id,
        view,
        config,
        ViewUpdateObservation {
            cancellation,
            delivered: None,
            expected_context: None,
        },
    )
    .await
}

struct ViewUpdateObservation<'a> {
    cancellation: Option<&'a tokio_util::sync::CancellationToken>,
    delivered: Option<&'a mut bool>,
    expected_context: Option<&'a str>,
}

async fn update_view_observed(
    bot: &Bot,
    chat_id: ChatId,
    message_id: MessageId,
    user_id: u64,
    view: View,
    config: Arc<AppConfig>,
    ViewUpdateObservation {
        cancellation,
        mut delivered,
        expected_context,
    }: ViewUpdateObservation<'_>,
) -> anyhow::Result<()> {
    let Some(generation) = view_admission(&view, &config, user_id, chat_id).await? else {
        return Ok(());
    };
    let mut view = view;
    view.admission_generation = Some(generation.clone());
    super::text_pages::prepare(&mut view, user_id, &config).await?;
    let ui_lock = config.ui_lock_for(user_id);
    let mut retries = 0;

    loop {
        let guard = ui_lock.lock().await;
        if cancellation.is_some_and(|token| token.is_cancelled())
            || !db::user::admission_is_current(user_id, &generation, &config.db).await?
            || expected_context
                .is_some_and(|context| !is_current_session(&config, user_id, message_id, context))
        {
            return Ok(());
        }
        let delay = config.sessions.get(&user_id).and_then(|session| {
            session.ui_refresh_blocked_until.and_then(|until| {
                (until - Utc::now())
                    .to_std()
                    .ok()
                    .filter(|delay| !delay.is_zero())
            })
        });
        if let Some(delay) = delay {
            drop(guard);
            if let Some(token) = cancellation {
                tokio::select! {
                    biased;
                    _ = token.cancelled() => return Ok(()),
                    _ = tokio::time::sleep(delay) => {}
                }
            } else {
                tokio::time::sleep(delay).await;
            }
            continue;
        }
        let message_id = config
            .sessions
            .get(&user_id)
            .map(|session| MessageId(session.last_menu_id))
            .unwrap_or(message_id);
        // Navigation can have deleted the previous menu during the lock wait.
        if message_id.0 <= 0 {
            let sent =
                send_new_view_inner(bot, chat_id, user_id, view, config, cancellation).await?;
            if sent {
                if let Some(delivered) = delivered.as_deref_mut() {
                    *delivered = true;
                }
            }
            return Ok(());
        }
        // Some persisted routes only reveal their input state after rendering.
        let _form_transition =
            config.begin_form_transition(user_id, Some(message_id.0), view.next_state.is_some());
        let mut edited = Cow::Borrowed(&view);
        let result = edit_existing_view(
            bot,
            &config,
            user_id,
            chat_id,
            message_id,
            &mut edited,
            DeliveryContext::Direct(cancellation),
        )
        .await;
        if matches!(
            result,
            Ok(EditViewResult::Updated(_) | EditViewResult::UnchangedAtTelegram(_))
        ) {
            if let Some(delivered) = delivered.as_deref_mut() {
                *delivered = true;
            }
        }
        if cancellation.is_some_and(|token| token.is_cancelled())
            && !matches!(result, Ok(EditViewResult::ReplacedHtml(_)))
        {
            if let Some(RequestError::RetryAfter(retry_after)) =
                result.as_ref().err().and_then(|error| error.downcast_ref())
            {
                block_user_ui_refresh(&config, user_id, retry_after.chrono_duration());
            }
            return Ok(());
        }
        match result {
            Ok(EditViewResult::Updated(mode) | EditViewResult::UnchangedAtTelegram(mode)) => {
                let payload_str = edited.payload.to_string();
                let committed = crate::core::update_user_state_for_admission(
                    &config,
                    user_id,
                    message_id.0,
                    &payload_str,
                    mode,
                    &generation,
                )
                .await;
                if committed {
                    publish_form(
                        &config,
                        user_id,
                        message_id,
                        &payload_str,
                        &generation,
                        edited.next_state.clone(),
                        cancellation,
                    )
                    .await?;
                }
                return Ok(());
            }
            Ok(EditViewResult::NotModified) => return Ok(()),
            Ok(EditViewResult::ReplacedHtml(new_message)) => {
                if commit_new_html_view(
                    bot,
                    &config,
                    chat_id,
                    user_id,
                    new_message,
                    view,
                    cancellation,
                )
                .await?
                {
                    if let Some(delivered) = delivered.as_deref_mut() {
                        *delivered = true;
                    }
                    delete_old_view(bot, chat_id, message_id, new_message);
                }
                return Ok(());
            }
            Ok(
                status @ (EditViewResult::MessageMissing
                | EditViewResult::ModeChanged
                | EditViewResult::ClassicFallback),
            ) => {
                match reanchor_view_cancellable(
                    bot,
                    (chat_id, message_id),
                    user_id,
                    view.clone(),
                    config.clone(),
                    cancellation,
                    status.replacement_mode(),
                )
                .await
                {
                    Err(error)
                        if matches!(
                            error.downcast_ref::<RequestError>(),
                            Some(RequestError::RetryAfter(_))
                        ) =>
                    {
                        let RequestError::RetryAfter(retry_after) =
                            error.downcast_ref::<RequestError>().unwrap()
                        else {
                            unreachable!()
                        };
                        let until =
                            block_user_ui_refresh(&config, user_id, retry_after.chrono_duration());
                        log_telegram_retry_after(
                            "UI mode change",
                            user_id,
                            retry_after.seconds(),
                            until,
                        );
                        if retries >= 2 {
                            return Err(error);
                        }
                        retries += 1;
                        // The next iteration waits without holding the UI lock.
                        // Retry only the new message; the action has already completed.
                    }
                    outcome => {
                        return outcome.map(|sent| {
                            if sent {
                                if let Some(delivered) = delivered.as_deref_mut() {
                                    *delivered = true;
                                }
                            }
                        })
                    }
                }
            }
            Err(error) if matches!(error.downcast_ref(), Some(RequestError::RetryAfter(_))) => {
                let RequestError::RetryAfter(retry_after) = error.downcast_ref().unwrap() else {
                    unreachable!();
                };
                let blocked_until =
                    block_user_ui_refresh(&config, user_id, retry_after.chrono_duration());
                log_telegram_retry_after(
                    "UI update",
                    user_id,
                    retry_after.seconds(),
                    blocked_until,
                );
                if retries >= 2 {
                    return Err(error);
                }
                retries += 1;
                // Release the UI lock while waiting so a newer graph request or Back
                // can supersede this update. Only message edits are retried.
                drop(guard);
                let delay = (blocked_until - Utc::now()).to_std().unwrap_or_default();
                if let Some(token) = cancellation {
                    tokio::select! {
                        biased;
                        _ = token.cancelled() => return Ok(()),
                        _ = tokio::time::sleep(delay) => {}
                    }
                } else {
                    tokio::time::sleep(delay).await;
                }
            }
            Err(e) => {
                if !e.is::<RequestError>() {
                    return Err(e);
                }
                log::info!("UI Mode transition for user {}: {}", user_id, e);
                return reanchor_view_cancellable(
                    bot,
                    (chat_id, message_id),
                    user_id,
                    view,
                    config,
                    cancellation,
                    NewViewMode::Preferred,
                )
                .await
                .map(|sent| {
                    if sent {
                        if let Some(delivered) = delivered.as_deref_mut() {
                            *delivered = true;
                        }
                    }
                });
            }
        }
    }
}

fn is_current_session(
    config: &AppConfig,
    user_id: u64,
    message_id: MessageId,
    context: &str,
) -> bool {
    config.sessions.get(&user_id).is_some_and(|session| {
        session.last_menu_id == message_id.0 && session.current_context == context
    })
}

async fn edit_existing_view(
    bot: &Bot,
    config: &Arc<AppConfig>,
    user_id: u64,
    chat_id: ChatId,
    message_id: MessageId,
    view: &mut Cow<'_, View>,
    delivery: DeliveryContext<'_>,
) -> Result<EditViewResult> {
    let cancellation = delivery.cancellation();
    let Some(generation) = view_admission(view, config, user_id, chat_id)
        .await
        .ok()
        .flatten()
    else {
        return Ok(EditViewResult::NotModified);
    };
    if cancellation.is_some_and(|token| token.is_cancelled()) {
        return Ok(EditViewResult::NotModified);
    }
    let current_mode = config.sessions.get(&user_id).map(|s| s.ui_message_mode);
    let mut classic_replacement = EditViewResult::ModeChanged;
    if super::html_ui::preferred(config, user_id).await {
        let edit_html = current_mode == Some(UiMessageMode::Html)
            && super::html_ui::renderer_matches(config, user_id, view);
        match super::html_ui::deliver(
            bot,
            config,
            user_id,
            chat_id,
            edit_html.then_some(message_id),
            view,
            delivery,
        )
        .await
        {
            Ok(DeliveryResult::Delivered(_)) if edit_html => {
                return Ok(EditViewResult::Updated(UiMessageMode::Html));
            }
            Ok(DeliveryResult::Delivered(id)) => return Ok(EditViewResult::ReplacedHtml(id)),
            Ok(DeliveryResult::Unchanged | DeliveryResult::Interrupted) => {
                return Ok(EditViewResult::NotModified);
            }
            Ok(DeliveryResult::Unavailable) => {
                classic_replacement = EditViewResult::ClassicFallback
            }
            Err(error) => {
                match error.downcast_ref::<RequestError>() {
                    Some(RequestError::RetryAfter(_)) => return Err(error),
                    Some(RequestError::Api(teloxide::ApiError::MessageNotModified)) => {
                        return Ok(EditViewResult::NotModified)
                    }
                    Some(error) if is_missing_message_error(error) => {
                        return Ok(EditViewResult::ModeChanged)
                    }
                    _ => {}
                }
                if !cancellation.is_some_and(|token| token.is_cancelled()) {
                    config.html_ui.delivery_failed(user_id, &generation);
                    log::warn!("HTML edit failed; using classic view: {error}");
                }
                return Ok(EditViewResult::ClassicFallback);
            }
        }
    }
    if super::text_pages::needs_classic_pagination(view) {
        if classic_replacement != EditViewResult::ClassicFallback
            || !matches!(
                current_mode,
                Some(UiMessageMode::Photo | UiMessageMode::Text)
            )
        {
            return Ok(classic_replacement);
        }
        super::text_pages::prepare_classic(view.to_mut(), user_id, config).await?;
        if view_admission(view, config, user_id, chat_id)
            .await?
            .is_none()
            || cancellation.is_some_and(|token| token.is_cancelled())
        {
            return Ok(EditViewResult::NotModified);
        }
    }
    let text = view.get_text();
    let kb = view.kb.clone();
    let edit_mode = if view.text_page.is_some() && view.image.is_none() {
        UiMessageMode::Text
    } else {
        view_mode(&view.get_plain_text())
    };
    if current_mode.is_some_and(|mode| mode != edit_mode) {
        return Ok(classic_replacement);
    }
    if edit_mode == UiMessageMode::Text {
        log::debug!(
            "UI view for user {} payload {} uses text mode: {} chars, caption limit {}, current message mode {:?}",
            user_id,
            view.payload.to_string(),
            text.chars().count(),
            TELEGRAM_PHOTO_CAPTION_LIMIT_CHARS,
            config.sessions.get(&user_id).map(|session| session.ui_message_mode)
        );
        let text = view.get_plain_text();
        let form = FormDelivery::capture(config, user_id, &generation, Some(message_id));
        let res = bot
            .edit_message_text(chat_id, message_id, text)
            .reply_markup(kb)
            .await;
        form.observe(&res).await;

        return match res {
            Ok(_) => Ok(EditViewResult::Updated(UiMessageMode::Text)),
            Err(RequestError::Api(teloxide::ApiError::MessageNotModified)) => {
                Ok(EditViewResult::UnchangedAtTelegram(UiMessageMode::Text))
            }
            Err(e) if is_missing_message_error(&e) => Ok(EditViewResult::MessageMissing),
            Err(e) => Err(e.into()),
        };
    }

    let mut delivery_view = view.as_ref().clone();
    let input_file =
        InputFile::memory(resolve_view_image(&mut delivery_view, user_id, config).await);
    if view_admission(&delivery_view, config, user_id, chat_id)
        .await
        .ok()
        .flatten()
        .is_none()
        || cancellation.is_some_and(|token| token.is_cancelled())
    {
        return Ok(EditViewResult::NotModified);
    }

    let media = InputMedia::Photo(
        InputMediaPhoto::new(input_file)
            .caption(text)
            .parse_mode(ParseMode::MarkdownV2),
    );

    let form = FormDelivery::capture(config, user_id, &generation, Some(message_id));
    let res = bot
        .edit_message_media(chat_id, message_id, media)
        .reply_markup(kb)
        .await;
    form.observe(&res).await;

    match res {
        Ok(_) => Ok(EditViewResult::Updated(UiMessageMode::Photo)),
        Err(RequestError::Api(teloxide::ApiError::MessageNotModified)) => {
            Ok(EditViewResult::UnchangedAtTelegram(UiMessageMode::Photo))
        }
        Err(e) if is_missing_message_error(&e) => Ok(EditViewResult::MessageMissing),
        Err(e) => Err(e.into()),
    }
}

pub(super) async fn reanchor_view_cancellable(
    bot: &Bot,
    (chat_id, old_message_id): (ChatId, MessageId),
    user_id: u64,
    view: View,
    config: Arc<AppConfig>,
    cancellation: Option<&tokio_util::sync::CancellationToken>,
    mode: NewViewMode,
) -> Result<bool> {
    if !send_new_view_with_mode(
        bot,
        chat_id,
        user_id,
        view,
        config.clone(),
        cancellation,
        mode,
    )
    .await?
    {
        return Ok(false);
    }
    let Some(new_message_id) = config
        .sessions
        .get(&user_id)
        .map(|s| MessageId(s.last_menu_id))
    else {
        return Ok(false);
    };
    Ok(delete_old_view(
        bot,
        chat_id,
        old_message_id,
        new_message_id,
    ))
}

fn delete_old_view(bot: &Bot, chat_id: ChatId, old: MessageId, new: MessageId) -> bool {
    if old == new {
        return false;
    }
    let b = bot.clone();
    crate::db::user::spawn_with_admission(async move {
        let _ = b.delete_message(chat_id, old).await;
    });
    true
}

pub(super) async fn view_admission(
    view: &View,
    config: &AppConfig,
    user_id: u64,
    chat_id: ChatId,
) -> Result<Option<String>> {
    if chat_id.0 != user_id as i64 {
        return Ok(None);
    }
    let current = db::user::admission_generation(user_id, &config.db).await?;
    if view
        .admission_generation
        .as_ref()
        .is_some_and(|expected| current.as_ref() != Some(expected))
    {
        return Ok(None);
    }
    let Some(generation) = current else {
        return Ok(None);
    };
    // Validate identities captured when values/names were read, not targets
    // inferred from today's room membership or from action-only callbacks.
    let sources: Vec<_> = view
        .displayed_resources
        .iter()
        .chain(
            view.notifications
                .iter()
                .flat_map(|item| item.source.iter().chain(item.additional_sources.iter())),
        )
        .cloned()
        .collect();
    if !super::view_access::sources_allowed(&sources, user_id, config).await? {
        return Ok(None);
    }
    for notification in &view.notifications {
        if let Some(crate::core::types::DisplaySource::Device { entity_id, .. }) =
            &notification.source
        {
            if !db::access::can_notify_entity(user_id, entity_id, &config.db).await? {
                return Ok(None);
            }
        }
    }
    // Rendered data can wait behind the UI lock, media generation, or a retry.
    // Recheck the source screen, including owner-bound text pages, at delivery.
    use crate::bot::router::{ControlPayload, SettingsPayload};
    let source = super::text_pages::source_payload(view, user_id, config).await?;
    let device = match source {
        Payload::DeviceDetails { device, .. }
        | Payload::Control(
            ControlPayload::DeviceControl { device, .. }
            | ControlPayload::QuickAction { device, .. },
        ) => Some((device, false)),
        Payload::TemperatureInput { device, .. } => Some((device, true)),
        Payload::Settings(settings) | Payload::AdminSettings(settings) => match settings {
            SettingsPayload::DeviceDetail { device, .. }
            | SettingsPayload::ToggleNotify { device, .. }
            | SettingsPayload::ToggleHide { device, .. }
            | SettingsPayload::EditName { device, .. }
            | SettingsPayload::StateAliases { device, .. }
            | SettingsPayload::EditStateAlias { device, .. }
            | SettingsPayload::StateAliasEditContext { device, .. }
            | SettingsPayload::StateAliasResetContext { device, .. }
            | SettingsPayload::ResetStateAlias { device, .. }
            | SettingsPayload::ToggleStateInversion { device, .. }
            | SettingsPayload::ToggleCritical { device, .. } => Some((device, false)),
            _ => None,
        },
        Payload::TextPage { .. } => return Ok(None),
        _ => None,
    };
    if let Some((device, control)) = device {
        let access = db::access::get_effective_device_access(
            user_id,
            user_id == config.root_user,
            device,
            &config.db,
        )
        .await?;
        if !access.can_view || (control && !access.can_control) {
            return Ok(None);
        }
    }
    if !db::admission_is_current(user_id, &generation, &config.db).await? {
        return Ok(None);
    }
    Ok(Some(generation))
}

async fn clear_ghost_session(config: &Arc<AppConfig>, user_id: u64) {
    config.clear_form_binding(user_id);
    config.sessions.remove(&user_id);
    config.html_ui.clear(user_id);

    if let Err(e) = db::clear_user_session(user_id, &config.db).await {
        log::error!("Failed to clear ghost session for user {}: {}", user_id, e);
    }
}

pub(super) fn block_user_ui_refresh(
    config: &Arc<AppConfig>,
    user_id: u64,
    retry_after: chrono::Duration,
) -> DateTime<Utc> {
    let extra_delay_s =
        i64::try_from(config.telegram_retry_after_extra_delay_s).unwrap_or(i64::MAX);
    let mut blocked_until = Utc::now() + retry_after + chrono::Duration::seconds(extra_delay_s);

    if let Some(mut session) = config.sessions.get_mut(&user_id) {
        if let Some(previous) = session.ui_refresh_blocked_until {
            blocked_until = blocked_until.max(previous);
        }
        session.ui_refresh_blocked_until = Some(blocked_until);
    }

    blocked_until
}

pub(super) fn ui_refresh_is_blocked(config: &AppConfig, user_id: u64) -> bool {
    config
        .sessions
        .get(&user_id)
        .is_some_and(|session| session.is_ui_refresh_blocked(Utc::now()))
}

fn is_missing_message_error(error: &RequestError) -> bool {
    matches!(
        error,
        RequestError::Api(teloxide::ApiError::MessageToEditNotFound)
            | RequestError::Api(teloxide::ApiError::MessageIdInvalid)
    )
}

fn log_telegram_refresh_error(context: &str, user_id: u64, error: &RequestError) {
    match error {
        RequestError::RetryAfter(retry_after) => {
            log::warn!(
                "{} for user {} hit Telegram rate limit: retry after {}s",
                context,
                user_id,
                retry_after.seconds()
            );
        }
        _ => log::warn!("{} for user {} failed: {}", context, user_id, error),
    }
}

fn log_telegram_retry_after(
    context: &str,
    user_id: u64,
    retry_after_s: u32,
    blocked_until: DateTime<Utc>,
) {
    log::warn!(
        "{} for user {} hit Telegram rate limit: retry after {}s, UI refresh blocked until {}",
        context,
        user_id,
        retry_after_s,
        blocked_until.to_rfc3339()
    );
}

async fn resolve_view_image(view: &mut View, user_id: u64, config: &Arc<AppConfig>) -> Vec<u8> {
    if let Some(image) = &view.image {
        return non_empty_image_or_placeholder(Some(image.as_slice()), "view image");
    }

    let background = crate::core::ui_background::resolve(config.clone(), user_id).await;
    if let Some((id, bytes)) = background {
        view.displayed_resources
            .push(crate::core::types::DisplaySource::Camera { id });
        non_empty_image_or_placeholder(Some(&bytes), "UI background")
    } else {
        non_empty_image_or_placeholder(None, "UI background")
    }
}

fn non_empty_image_or_placeholder(image: Option<&[u8]>, source: &str) -> Vec<u8> {
    match image {
        Some(bytes) if !bytes.is_empty() => bytes.to_vec(),
        Some(_) => {
            log::warn!("{} is empty; using UI placeholder", source);
            crate::bot::utils::UI_PLACEHOLDER_BYTES.to_vec()
        }
        None => crate::bot::utils::UI_PLACEHOLDER_BYTES.to_vec(),
    }
}

#[cfg(test)]
async fn send_new_view(
    bot: &Bot,
    chat_id: ChatId,
    user_id: u64,
    view: View,
    config: Arc<AppConfig>,
) -> Result<()> {
    send_new_view_cancellable(bot, chat_id, user_id, view, config, None).await
}

pub(super) async fn send_new_view_cancellable(
    bot: &Bot,
    chat_id: ChatId,
    user_id: u64,
    view: View,
    config: Arc<AppConfig>,
    cancellation: Option<&tokio_util::sync::CancellationToken>,
) -> Result<()> {
    // Serialize new messages and session publication with edits/reanchors. An
    // in-flight Telegram request must finish before the newer screen is sent.
    let ui_lock = config.ui_lock_for(user_id);
    let _guard = if let Some(token) = cancellation {
        tokio::select! {
            biased;
            _ = token.cancelled() => return Ok(()),
            guard = ui_lock.lock() => guard,
        }
    } else {
        ui_lock.lock().await
    };
    send_new_view_inner(bot, chat_id, user_id, view, config, cancellation)
        .await
        .map(|_| ())
}

pub(crate) async fn send_new_view_inner(
    bot: &Bot,
    chat_id: ChatId,
    user_id: u64,
    view: View,
    config: Arc<AppConfig>,
    cancellation: Option<&tokio_util::sync::CancellationToken>,
) -> Result<bool> {
    send_new_view_with_mode(
        bot,
        chat_id,
        user_id,
        view,
        config,
        cancellation,
        NewViewMode::Preferred,
    )
    .await
}

async fn commit_new_html_view(
    bot: &Bot,
    config: &Arc<AppConfig>,
    chat_id: ChatId,
    user_id: u64,
    message: MessageId,
    view: View,
    cancellation: Option<&tokio_util::sync::CancellationToken>,
) -> Result<bool> {
    let generation = view
        .admission_generation
        .as_deref()
        .context("Missing view admission")?;
    let context = view.payload.to_string();
    let committed = !cancellation.is_some_and(|token| token.is_cancelled())
        && crate::core::update_user_state_for_admission(
            config,
            user_id,
            message.0,
            &context,
            UiMessageMode::Html,
            generation,
        )
        .await;
    if !committed {
        config.html_ui.clear_view(user_id);
        let _ = bot.delete_message(chat_id, message).await;
        return Ok(false);
    }
    publish_form(
        config,
        user_id,
        message,
        &context,
        generation,
        view.next_state,
        cancellation,
    )
    .await?;
    Ok(true)
}

async fn send_new_view_with_mode(
    bot: &Bot,
    chat_id: ChatId,
    user_id: u64,
    view: View,
    config: Arc<AppConfig>,
    cancellation: Option<&tokio_util::sync::CancellationToken>,
    mode: NewViewMode,
) -> Result<bool> {
    if cancellation.is_some_and(|token| token.is_cancelled()) {
        return Ok(false);
    }
    let Some(generation) = view_admission(&view, &config, user_id, chat_id).await? else {
        return Ok(false);
    };
    let mut view = view;
    view.admission_generation = Some(generation.clone());
    let _form_transition = config.begin_form_transition(user_id, None, view.next_state.is_some());

    let try_html =
        matches!(mode, NewViewMode::Preferred) && super::html_ui::preferred(&config, user_id).await;
    if try_html {
        match super::html_ui::deliver(
            bot,
            &config,
            user_id,
            chat_id,
            None,
            &view,
            DeliveryContext::Direct(cancellation),
        )
        .await
        {
            Ok(DeliveryResult::Delivered(message)) => {
                return commit_new_html_view(
                    bot,
                    &config,
                    chat_id,
                    user_id,
                    message,
                    view,
                    cancellation,
                )
                .await;
            }
            Ok(DeliveryResult::Unavailable) => {}
            Ok(DeliveryResult::Unchanged | DeliveryResult::Interrupted) => return Ok(false),
            Err(error)
                if matches!(
                    error.downcast_ref::<RequestError>(),
                    Some(RequestError::RetryAfter(_))
                ) =>
            {
                return Err(error)
            }
            Err(error) => {
                if !cancellation.is_some_and(|token| token.is_cancelled()) {
                    config.html_ui.delivery_failed(user_id, &generation);
                    log::warn!("HTML delivery failed; using classic view: {error}");
                }
            }
        }
        if view_admission(&view, &config, user_id, chat_id)
            .await?
            .is_none()
            || cancellation.is_some_and(|token| token.is_cancelled())
        {
            return Ok(false);
        }
    }
    if try_html || matches!(mode, NewViewMode::ClassicFallback) {
        view.notice.get_or_insert_with(|| {
            super::personal::words(
                view.lang,
                "Этот экран открыт обычным видом. Выбор HTML сохранён.",
                "This screen uses the classic view. Your HTML preference is saved.",
            )
            .into()
        });
    }
    super::text_pages::prepare_classic(&mut view, user_id, &config).await?;
    let payload_str = view.payload.to_string();
    let text = view.get_text();

    let (message, mode) = if (view.text_page.is_some() && view.image.is_none())
        || view_mode(&view.get_plain_text()) == UiMessageMode::Text
    {
        log::debug!(
            "New UI view for user {} payload {} uses text mode: {} chars exceed Telegram photo caption limit {}",
            user_id,
            view.payload.to_string(),
            text.chars().count(),
            TELEGRAM_PHOTO_CAPTION_LIMIT_CHARS
        );
        if view_admission(&view, &config, user_id, chat_id)
            .await?
            .is_none()
            || cancellation.is_some_and(|token| token.is_cancelled())
        {
            return Ok(false);
        }
        let form = FormDelivery::capture(&config, user_id, &generation, None);
        let sent = bot
            .send_message(chat_id, view.get_plain_text())
            .reply_markup(view.kb)
            .await;
        form.observe(&sent).await;

        (sent?.id, UiMessageMode::Text)
    } else {
        let image = resolve_view_image(&mut view, user_id, &config).await;
        if view_admission(&view, &config, user_id, chat_id)
            .await?
            .is_none()
            || cancellation.is_some_and(|token| token.is_cancelled())
        {
            return Ok(false);
        }
        let form = FormDelivery::capture(&config, user_id, &generation, None);
        let sent = bot
            .send_photo(chat_id, InputFile::memory(image))
            .caption(&text)
            .parse_mode(ParseMode::MarkdownV2)
            .reply_markup(view.kb)
            .await;
        form.observe(&sent).await;
        (sent?.id, UiMessageMode::Photo)
    };

    if cancellation.is_some_and(|token| token.is_cancelled())
        || !crate::core::update_user_state_for_admission(
            &config,
            user_id,
            message.0,
            &payload_str,
            mode,
            &generation,
        )
        .await
    {
        let _ = bot.delete_message(chat_id, message).await;
        return Ok(false);
    }
    config.html_ui.clear_view(user_id);
    publish_form(
        &config,
        user_id,
        message,
        &payload_str,
        &generation,
        view.next_state,
        cancellation,
    )
    .await?;
    Ok(true)
}

fn view_mode(text: &str) -> UiMessageMode {
    // Compact formatting must not disable the configured background. Text is
    // only a fallback for captions that exceed Telegram's photo limit.
    if should_send_view_as_text(text) {
        UiMessageMode::Text
    } else {
        UiMessageMode::Photo
    }
}

fn should_send_view_as_text(text: &str) -> bool {
    super::text_pages::text_len(text) > TELEGRAM_PHOTO_CAPTION_LIMIT_CHARS
}

// --- ОБРАБОТЧИКИ ДИАЛОГОВ ---

pub(crate) async fn cancel_input_payload(
    state: &State,
    user: u64,
    config: &AppConfig,
) -> Result<Payload> {
    if let State::WaitingForNameDraft { draft_id, .. } = state {
        sqlx::query("UPDATE ui_drafts SET status='cancelled',revision=revision+1 WHERE id=? AND owner_id=? AND kind='device_name' AND status='editing'")
            .bind(draft_id).bind(user as i64).execute(&config.db).await?;
    }
    input_back_payload(state, user, config).await
}

async fn input_back_payload(state: &State, user: u64, config: &AppConfig) -> Result<Payload> {
    use crate::bot::router::{ControlPayload, SettingsPayload};
    Ok(match state {
        State::EditUserAlias { user_id } => {
            Payload::Admin(AdminPayload::UserProfile { id: *user_id })
        }
        State::ScheduleDraftTime { id, .. } => {
            Payload::Schedule(super::schedule_drafts::SchedulePayload::Review { id: *id })
        }
        State::PersonalQuietHours => Payload::Personal(super::personal::PersonalPayload::Settings),
        State::ExactTemperature { room_id, device_id }
        | State::WaitingForGraphInterval { room_id, device_id } => {
            Payload::Control(ControlPayload::DeviceControl {
                room: *room_id,
                device: *device_id,
            })
        }
        State::WaitingForName { room_id, device_id }
        | State::WaitingForNameDraft {
            room_id, device_id, ..
        }
        | State::WaitingForStateAlias {
            room_id, device_id, ..
        } => {
            let back = SettingsPayload::DeviceDetail {
                room: *room_id,
                device: *device_id,
            };
            if matches!(
                current_input_payload(config, user).await?,
                Some(Payload::AdminSettings(_))
            ) {
                Payload::AdminSettings(back)
            } else {
                settings_payload_for_current_session(config, Some(user), back).await?
            }
        }
        State::AddActionScheduleTime { target, .. }
        | State::EditActionScheduleTime { target, .. } => {
            Payload::Admin(AdminPayload::ActionSchedules { target: *target })
        }
        State::EditRecordingRule { room_id, rule_id }
        | State::EditRecordingRuleNumber {
            room_id, rule_id, ..
        }
        | State::EditRecordingRuleActiveTime { room_id, rule_id }
        | State::EditRecordingRuleConditionValue {
            room_id, rule_id, ..
        }
        | State::AddRecordingRuleGroupForEdit { room_id, rule_id } => {
            Payload::Admin(AdminPayload::RecordingRuleDetail {
                room: *room_id,
                rule: *rule_id,
            })
        }
        State::RecordingRuleWizardSourceValue { .. }
        | State::RecordingRuleWizardActiveTimeValue
        | State::RecordingRuleWizardConditionValue
        | State::AddRecordingRuleGroupForWizard => {
            let current_id = match current_input_payload(config, user).await? {
                Some(Payload::Admin(
                    AdminPayload::WizardResume { id } | AdminPayload::WizardDraft { id, .. },
                )) => Some(id),
                _ => config.sessions.get(&user).and_then(|session| {
                    session
                        .recording_rule_wizard
                        .as_ref()
                        .and_then(|wizard| wizard.draft_id)
                }),
            };
            let draft = match current_id {
                Some(id) => db::ui_drafts::load(id, user, "recording_rule", &config.db).await?,
                None => db::ui_drafts::latest(user, "recording_rule", &config.db).await?,
            };
            draft
                .map(|draft| Payload::Admin(AdminPayload::WizardResume { id: draft.id }))
                .unwrap_or(Payload::Home)
        }
        State::AddRecordingRule { room_id } => {
            match recording_text_draft(config, user, *room_id).await {
                Ok(Some(wizard)) => wizard
                    .draft_id
                    .map(|id| Payload::Admin(AdminPayload::WizardResume { id }))
                    .unwrap_or(Payload::Home),
                _ => Payload::Admin(AdminPayload::RecordingRules { room: *room_id }),
            }
        }
        State::AddCamera { room_id } => {
            Payload::Admin(AdminPayload::RoomCameras { room: *room_id })
        }
        State::RenameActionGroup { group_id } => {
            Payload::Admin(AdminPayload::ActionGroupDetail { group: *group_id })
        }
        State::RenameHaNativeTarget { target_id } => {
            Payload::Admin(AdminPayload::HaNativeActionDetail { action: *target_id })
        }
        State::Idle => match current_input_payload(config, user).await? {
            Some(Payload::Command(
                CommandPayload::Choice { id, .. }
                | CommandPayload::Choose { id, .. }
                | CommandPayload::CancelChoice { id },
            )) => db::command_choices::get(id, user, &config.db)
                .await?
                .and_then(|record| {
                    serde_json::from_str::<crate::core::commands::ChoiceContext>(
                        &record.context_json,
                    )
                    .ok()
                })
                .map(|context| context.back.for_refresh())
                .unwrap_or(Payload::Home),
            _ => Payload::Home,
        },
        _ => Payload::Home,
    })
}

pub async fn handle_custom_interval(
    bot: Bot,
    msg: Message,
    config: Arc<AppConfig>,
    dialogue: MyDialogue,
    (device_id, room_id): (i64, i64),
) -> Result<()> {
    let text = msg.text().unwrap_or("").trim();

    // Пытаемся распарсить ввод
    if let Some(hours) = text.parse::<u32>().ok().filter(|hours| {
        (1..=crate::bot::screens::control::sensor_view::MAX_PERIOD_HOURS).contains(hours)
    }) {
        let user_id = msg.from.as_ref().context("User context missing")?.id.0;
        let mut new_payload = crate::bot::screens::control::sensor_view::saved_chart_payload(
            user_id, room_id, device_id, &config,
        )
        .await?;
        if let Payload::Control(crate::bot::router::ControlPayload::QuickAction { cmd, .. }) =
            &mut new_payload
        {
            match cmd {
                crate::bot::router::DeviceCmd::ShowChart { h, .. } => *h = hours,
                crate::bot::router::DeviceCmd::ShowChartRange { start, end } => {
                    *start = *end - i64::from(hours) * 3600
                }
                _ => {}
            }
        }

        // Завершаем диалог с ПЕРЕХОДОМ на новый график
        return finalize_dialogue(bot, dialogue, msg, config, Some(new_payload)).await;
    }

    report_input_error(
        &bot,
        &msg,
        "⚠️ Ошибка: введите целое число часов от 1 до 240.".to_string(),
    )
    .await
}

pub async fn handle_device_name_input(
    bot: Bot,
    msg: Message,
    config: Arc<AppConfig>,
    dialogue: MyDialogue,
    (device_id, room_id, draft_id): (i64, i64, Option<i64>),
) -> Result<()> {
    let Some(user) = msg.from.as_ref() else {
        return Ok(());
    };
    let user_id = user.id.0;
    if !msg.chat.is_private() || msg.chat.id.0 != user_id as i64 || user_id != config.root_user {
        return Ok(());
    }
    let lang = db::get_user_language(user_id, &config.db)
        .await?
        .unwrap_or(config.default_language);
    let Some(draft_id) = draft_id else {
        bot.send_message(
            msg.chat.id,
            super::personal::words(
                lang,
                "Форма устарела. Нажмите «Изменить имя» снова.",
                "This form expired. Open Rename again.",
            ),
        )
        .await?;
        return Ok(());
    };
    let Some(raw) = msg.text() else {
        return Ok(());
    };
    if raw.starts_with('/') {
        return Ok(());
    }
    let Ok(name) = db::devices::validate_device_name(raw) else {
        bot.send_message(
            msg.chat.id,
            super::personal::words(
                lang,
                "Введите имя длиной 1–128 символов без переносов строки и управляющих символов.",
                "Enter a name of 1–128 characters without line breaks or control characters.",
            ),
        )
        .await?;
        return Ok(());
    };
    let back = settings_payload_for_current_session(
        &config,
        Some(user_id),
        crate::bot::router::SettingsPayload::DeviceDetail {
            room: room_id,
            device: device_id,
        },
    )
    .await?;
    {
        let _lifecycle = config.admission_lifecycle.lock().await;
        if !db::user_exists(user_id, &config.db).await {
            return Ok(());
        }
        let current = dialogue.get().await?.unwrap_or_default();
        if !matches!(current, State::WaitingForNameDraft { device_id: d, room_id: r, draft_id: draft } if d == device_id && r == room_id && draft == draft_id)
        {
            return Ok(());
        }
        let expected = crate::bot::router::SettingsPayload::EditName {
            room: room_id,
            device: device_id,
        };
        if !matches!(current_input_payload(&config, user_id).await?,
            Some(Payload::Settings(payload) | Payload::AdminSettings(payload)) if payload == expected)
        {
            return Ok(());
        }
        let Some(device) = db::devices::get_device_by_id(device_id, &config.db).await? else {
            return Ok(());
        };
        if !db::devices::commit_name_draft(user_id, device_id, draft_id, name, &config.db).await? {
            return Ok(());
        }
        config
            .name_aliases
            .insert(device.entity_id, name.to_owned());
    }
    finalize_dialogue(bot, dialogue, msg, config, Some(back)).await
}

pub async fn handle_state_alias_input(
    bot: Bot,
    msg: Message,
    config: Arc<AppConfig>,
    dialogue: MyDialogue,
    (device_id, original_state, room_id): (i64, String, i64),
) -> Result<()> {
    if msg.from.as_ref().map(|u| u.id.0) != Some(config.root_user) {
        return finalize_dialogue(bot, dialogue, msg, config, Some(Payload::Home)).await;
    }

    let alias = msg.text().unwrap_or("").trim();
    if alias.is_empty() {
        let err_msg = bot
            .send_message(msg.chat.id, "Ошибка: алиас не должен быть пустым.")
            .await?;
        crate::bot::utils::spawn_delayed_delete(bot.clone(), msg.chat.id, err_msg.id, 5);
        return finalize_dialogue(bot, dialogue, msg, config, None).await;
    }

    if alias.chars().count() > 40 {
        let err_msg = bot
            .send_message(
                msg.chat.id,
                "Ошибка: алиас должен быть не длиннее 40 символов.",
            )
            .await?;
        crate::bot::utils::spawn_delayed_delete(bot.clone(), msg.chat.id, err_msg.id, 5);
        return finalize_dialogue(bot, dialogue, msg, config, None).await;
    }

    let Some(device) = crate::db::devices::get_device_by_id(device_id, &config.db).await? else {
        let err_msg = bot
            .send_message(msg.chat.id, "Устройство не найдено.")
            .await?;
        crate::bot::utils::spawn_delayed_delete(bot.clone(), msg.chat.id, err_msg.id, 5);
        return finalize_dialogue(bot, dialogue, msg, config, Some(Payload::Home)).await;
    };

    crate::db::devices::set_state_alias(&device.entity_id, &original_state, alias, &config.db)
        .await?;
    config.set_state_alias_cache(&device.entity_id, &original_state, alias.to_string());

    let target_payload = settings_payload_for_current_session(
        &config,
        msg.from.as_ref().map(|user| user.id.0),
        crate::bot::router::SettingsPayload::StateAliases {
            room: room_id,
            device: device_id,
        },
    )
    .await?;

    finalize_dialogue(bot, dialogue, msg, config, Some(target_payload)).await
}

async fn settings_payload_for_current_session(
    config: &AppConfig,
    user_id: Option<u64>,
    payload: crate::bot::router::SettingsPayload,
) -> Result<Payload> {
    let from_admin_settings = if let Some(user) = user_id {
        matches!(
            current_input_payload(config, user).await?,
            Some(Payload::AdminSettings(_))
        )
    } else {
        false
    };
    Ok(if from_admin_settings {
        Payload::AdminSettings(payload)
    } else {
        Payload::Settings(payload)
    })
}

pub async fn handle_user_alias_input(
    bot: Bot,
    msg: Message,
    config: Arc<AppConfig>,
    dialogue: MyDialogue,
    user_id: u64,
) -> Result<()> {
    if msg.from.as_ref().map(|user| user.id.0) != Some(config.root_user) {
        return finalize_dialogue(bot, dialogue, msg, config, Some(Payload::Home)).await;
    }
    if user_id != config.root_user && !crate::db::user_exists(user_id, &config.db).await {
        return finalize_dialogue(
            bot,
            dialogue,
            msg,
            config,
            Some(Payload::Admin(crate::bot::router::AdminPayload::ListUsers)),
        )
        .await;
    }
    let lang = crate::db::get_user_language(config.root_user, &config.db)
        .await?
        .unwrap_or(config.default_language);
    let input = msg.text().unwrap_or("").trim();
    if input.is_empty() || input.chars().count() > 80 {
        bot.send_message(
            msg.chat.id,
            if lang == crate::i18n::Language::Ru {
                "Введите псевдоним длиной от 1 до 80 символов или - для сброса."
            } else {
                "Enter an alias between 1 and 80 characters, or - to reset."
            },
        )
        .await?;
        return Ok(());
    }
    crate::db::user_display::set_alias(user_id, (input != "-").then_some(input), &config.db)
        .await?;
    finalize_dialogue(
        bot,
        dialogue,
        msg,
        config,
        Some(Payload::Admin(
            crate::bot::router::AdminPayload::UserProfile { id: user_id },
        )),
    )
    .await
}

pub async fn handle_add_user_input(
    bot: Bot,
    msg: Message,
    config: Arc<AppConfig>,
    dialogue: MyDialogue,
) -> Result<()> {
    if msg.from.as_ref().map(|u| u.id.0) != Some(config.root_user) {
        return finalize_dialogue(bot, dialogue, msg, config, Some(Payload::Home)).await;
    }

    match parse_user_id(&msg) {
        Ok(user_id) => {
            crate::db::add_user(user_id, &config.db).await?;
            finalize_dialogue(
                bot,
                dialogue,
                msg,
                config,
                Some(Payload::Admin(crate::bot::router::AdminPayload::ListUsers)),
            )
            .await
        }
        Err(text) => {
            let err_msg = bot.send_message(msg.chat.id, text).await?;
            crate::bot::utils::spawn_delayed_delete(bot.clone(), msg.chat.id, err_msg.id, 5);
            finalize_dialogue(bot, dialogue, msg, config, None).await
        }
    }
}

pub async fn handle_delete_user_input(
    bot: Bot,
    msg: Message,
    config: Arc<AppConfig>,
    dialogue: MyDialogue,
) -> Result<()> {
    if msg.from.as_ref().map(|u| u.id.0) != Some(config.root_user) {
        return finalize_dialogue(bot, dialogue, msg, config, Some(Payload::Home)).await;
    }

    match parse_user_id(&msg) {
        Ok(user_id) if user_id == config.root_user => {
            let err_msg = bot
                .send_message(msg.chat.id, "Root пользователя нельзя удалить.")
                .await?;
            crate::bot::utils::spawn_delayed_delete(bot.clone(), msg.chat.id, err_msg.id, 5);
            finalize_dialogue(bot, dialogue, msg, config, None).await
        }
        Ok(user_id) => {
            finalize_dialogue(
                bot,
                dialogue,
                msg,
                config,
                Some(Payload::Admin(
                    crate::bot::router::AdminPayload::ConfirmDeleteUser { id: user_id },
                )),
            )
            .await
        }
        Err(text) => {
            let err_msg = bot.send_message(msg.chat.id, text).await?;
            crate::bot::utils::spawn_delayed_delete(bot.clone(), msg.chat.id, err_msg.id, 5);
            finalize_dialogue(bot, dialogue, msg, config, None).await
        }
    }
}

pub async fn handle_add_camera_input(
    bot: Bot,
    msg: Message,
    config: Arc<AppConfig>,
    dialogue: MyDialogue,
    room_id: i64,
) -> Result<()> {
    if msg.from.as_ref().map(|u| u.id.0) != Some(config.root_user) {
        return finalize_dialogue(bot, dialogue, msg, config, Some(Payload::Home)).await;
    }

    match parse_camera_input(msg.text().unwrap_or(""), config.camera_default_clip_s) {
        Ok(input) => {
            crate::db::cameras::add_manual_camera(
                crate::db::cameras::NewCamera {
                    name: &input.name,
                    room_id,
                    stream_url: &input.stream_url,
                    snapshot_url: input.snapshot_url.as_deref(),
                    clip_seconds: input.clip_seconds,
                },
                &config.db,
            )
            .await?;

            finalize_dialogue(
                bot,
                dialogue,
                msg,
                config,
                Some(Payload::Admin(
                    crate::bot::router::AdminPayload::RoomCameras { room: room_id },
                )),
            )
            .await
        }
        Err(text) => {
            let err_msg = bot.send_message(msg.chat.id, text).await?;
            crate::bot::utils::spawn_delayed_delete(bot.clone(), msg.chat.id, err_msg.id, 8);
            finalize_dialogue(bot, dialogue, msg, config, None).await
        }
    }
}

async fn current_input_payload(config: &AppConfig, owner: u64) -> Result<Option<Payload>> {
    let mut payload = config
        .sessions
        .get(&owner)
        .and_then(|session| Payload::from_string(&session.current_context).ok());
    if let Some(Payload::TextPage { screen, .. }) = payload {
        payload = db::ui_text_pages::context(screen, owner, &config.db)
            .await?
            .and_then(|context| serde_json::from_str::<serde_json::Value>(&context).ok())
            .and_then(|context| {
                context
                    .get("source")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|source| Payload::from_string(source).ok())
            });
    }
    Ok(payload)
}

pub(crate) async fn recording_text_draft(
    config: &AppConfig,
    owner: u64,
    room: i64,
) -> Result<Option<crate::bot::recording_rule_wizard::RecordingRuleWizard>> {
    let context = current_input_payload(config, owner).await?;
    let current = config
        .sessions
        .get(&owner)
        .and_then(|session| session.recording_rule_wizard.clone());
    // The independent legacy form must not accidentally edit an unrelated saved draft.
    if matches!(
        context,
        Some(Payload::Admin(AdminPayload::PromptAddRecordingRule { .. }))
    ) {
        return Ok(None);
    }
    let context_id = match context {
        Some(Payload::Admin(
            AdminPayload::WizardResume { id } | AdminPayload::WizardDraft { id, .. },
        )) => Some(id),
        _ => None,
    };
    let from_wizard =
        context_id.is_some() || current.as_ref().is_some_and(|wizard| wizard.editing_text);
    if !from_wizard {
        return Ok(None);
    }
    let id = context_id.or_else(|| current.as_ref().and_then(|wizard| wizard.draft_id));
    let wizard = if id.is_some() {
        crate::bot::recording_rule_wizard::restore_draft(config, owner, id).await?
    } else {
        current
    };
    let wizard = wizard
        .filter(|wizard| {
            wizard.editing_text && wizard.room_id == room && wizard.committed_rule_id.is_none()
        })
        .context("Recording draft is expired or no longer accepting text")?;
    if let Some(mut session) = config.sessions.get_mut(&owner) {
        session.recording_rule_wizard = Some(wizard.clone());
    }
    Ok(Some(wizard))
}

async fn restore_recording_wizard_input(config: &AppConfig, owner: u64) -> Result<()> {
    let current = config
        .sessions
        .get(&owner)
        .and_then(|session| session.recording_rule_wizard.clone());
    let context = current_input_payload(config, owner).await?;
    let id = match context {
        Some(Payload::Admin(
            AdminPayload::WizardResume { id } | AdminPayload::WizardDraft { id, .. },
        )) => Some(id),
        _ => current.as_ref().and_then(|wizard| wizard.draft_id),
    };
    if current.is_some() && id.is_none() {
        return Ok(());
    }
    let saved = crate::bot::recording_rule_wizard::restore_draft(config, owner, id).await?;
    if let Some(mut session) = config.sessions.get_mut(&owner) {
        session.recording_rule_wizard = saved;
    }
    Ok(())
}

pub async fn handle_add_recording_rule_input(
    bot: Bot,
    msg: Message,
    config: Arc<AppConfig>,
    dialogue: MyDialogue,
    room_id: i64,
) -> Result<()> {
    if msg.from.as_ref().map(|u| u.id.0) != Some(config.root_user) {
        return finalize_dialogue(bot, dialogue, msg, config, Some(Payload::Home)).await;
    }

    let user_id = msg.from.as_ref().context("User context missing")?.id.0;
    let editing_wizard = match recording_text_draft(&config, user_id, room_id).await {
        Ok(wizard) => wizard,
        Err(_) => return finish_stale_wizard_input(&bot, &dialogue, &msg).await,
    };
    if editing_wizard.is_some() {
        if let Some(mut session) = config.sessions.get_mut(&user_id) {
            if let Some(wizard) = session.recording_rule_wizard.as_mut() {
                wizard.raw_text = Some(msg.text().unwrap_or("").to_owned());
            }
        }
        crate::bot::recording_rule_wizard::persist_draft(&config, user_id).await?;
    }

    match parse_recording_rule_input(
        msg.text().unwrap_or(""),
        config.camera_recording_max_tail_seconds,
        config.camera_recording_max_segment_seconds,
    ) {
        Ok(input) => {
            let cameras = crate::db::cameras::list_room_cameras(room_id, &config.db).await?;
            if !cameras.iter().any(|camera| camera.id == input.camera_id) {
                if editing_wizard.is_some() {
                    return report_input_error(
                        &bot,
                        &msg,
                        "Строка 2: камера не принадлежит выбранной комнате.".into(),
                    )
                    .await;
                }
                let err_msg = bot
                    .send_message(
                        msg.chat.id,
                        "Ошибка: камера не принадлежит выбранной комнате.",
                    )
                    .await?;
                crate::bot::utils::spawn_delayed_delete(bot.clone(), msg.chat.id, err_msg.id, 8);
                return finalize_dialogue(bot, dialogue, msg, config, None).await;
            }

            if let Some(mut wizard) = editing_wizard {
                // Parse first; assign the complete legacy block only after all checks pass.
                // Fields absent from that block (groups/window/pre-roll) remain unchanged.
                let conditions = input
                    .conditions
                    .iter()
                    .map(
                        |condition| crate::bot::recording_rule_wizard::WizardCondition {
                            entity_id: condition.entity_id.clone(),
                            operator: condition.operator,
                            from_state: condition.from_state.clone(),
                            to_state: condition.to_state.clone(),
                            value: condition.value.clone(),
                        },
                    )
                    .collect::<Vec<_>>();
                let source_id: Option<i64> =
                    sqlx::query_scalar("SELECT id FROM devices WHERE entity_id=? AND archived=0")
                        .bind(&conditions[0].entity_id)
                        .fetch_optional(&config.db)
                        .await?;
                if wizard.source_device_id.is_none() {
                    wizard.source_device_id = source_id;
                }
                if wizard.source_mode.is_none() {
                    wizard.source_mode =
                        Some(crate::bot::recording_rule_wizard::WizardTriggerMode::AnyChange);
                }
                // Use the revision after retaining the user's raw text.
                if let Some(current) = config
                    .sessions
                    .get(&user_id)
                    .and_then(|session| session.recording_rule_wizard.clone())
                {
                    wizard.revision = current.revision;
                }
                apply_recording_rule_input_to_wizard(&mut wizard, input, conditions);
                if let Some(mut session) = config.sessions.get_mut(&user_id) {
                    session.recording_rule_wizard = Some(wizard);
                }
                crate::bot::recording_rule_wizard::persist_draft(&config, user_id).await?;
                return finalize_dialogue(
                    bot,
                    dialogue,
                    msg,
                    config,
                    Some(Payload::Admin(AdminPayload::WizardConfirmGroups)),
                )
                .await;
            }

            let pre_roll_enabled = crate::db::settings::get_i64(
                crate::db::settings::CAMERA_PRE_ROLL_ENABLED,
                &config.db,
            )
            .await?
            .unwrap_or(0)
                != 0;

            let conditions = input
                .conditions
                .iter()
                .map(
                    |condition| crate::db::camera_recording_rules::NewRecordingConditionDraft {
                        entity_id: &condition.entity_id,
                        operator: condition.operator,
                        from_state: condition.from_state.as_deref(),
                        to_state: condition.to_state.as_deref(),
                        value: condition.value.as_deref(),
                    },
                )
                .collect::<Vec<_>>();
            crate::db::camera_recording_rules::create_rule_with_conditions_and_groups(
                crate::db::camera_recording_rules::NewRecordingRule {
                    name: &input.name,
                    camera_id: input.camera_id,
                    condition_logic: input.logic,
                    tail_seconds: i64::from(input.tail_seconds),
                    max_segment_seconds: i64::from(input.max_segment_seconds),
                    cooldown_s: i64::from(input.cooldown_s),
                    retention_days: i64::from(input.retention_days),
                    pre_roll_enabled,
                    pre_roll_seconds: crate::db::camera_recording_rules::DEFAULT_PRE_ROLL_SECONDS,
                },
                &conditions,
                &[],
                &config.db,
            )
            .await?;

            finalize_dialogue(
                bot,
                dialogue,
                msg,
                config,
                Some(Payload::Admin(
                    crate::bot::router::AdminPayload::RecordingRules { room: room_id },
                )),
            )
            .await
        }
        Err(text) => {
            if editing_wizard.is_some() {
                return report_input_error(&bot, &msg, text).await;
            }
            let err_msg = bot.send_message(msg.chat.id, text).await?;
            crate::bot::utils::spawn_delayed_delete(bot.clone(), msg.chat.id, err_msg.id, 10);
            finalize_dialogue(bot, dialogue, msg, config, None).await
        }
    }
}

pub async fn handle_add_recording_rule_group_input(
    bot: Bot,
    msg: Message,
    config: Arc<AppConfig>,
    dialogue: MyDialogue,
    room_id: Option<i64>,
) -> Result<()> {
    if msg.from.as_ref().map(|u| u.id.0) != Some(config.root_user) {
        return finalize_dialogue(bot, dialogue, msg, config, Some(Payload::Home)).await;
    }

    let name = match parse_recording_rule_group_name(msg.text().unwrap_or("")) {
        Ok(name) => name,
        Err(text) => {
            report_input_error(&bot, &msg, text).await?;
            return Ok(());
        }
    };

    let group_id = crate::db::camera_recording_rule_groups::create_group(&name, &config.db).await?;
    let group_id_text = group_id.to_string();
    let _ = crate::db::activity_log::log(
        crate::db::activity_log::NewActivity {
            user_id: msg.from.as_ref().map(|user| user.id.0),
            kind: "recording",
            entity_type: "rule_group",
            entity_id: Some(&group_id_text),
            action: "rule_group.create",
            status: "ok",
            message: Some(&name),
        },
        &config.db,
    )
    .await;
    finalize_dialogue(
        bot,
        dialogue,
        msg,
        config,
        Some(recording_rule_group_detail_payload(room_id, group_id)),
    )
    .await
}

pub async fn handle_add_recording_rule_group_for_wizard_input(
    bot: Bot,
    msg: Message,
    config: Arc<AppConfig>,
    dialogue: MyDialogue,
) -> Result<()> {
    if msg.from.as_ref().map(|u| u.id.0) != Some(config.root_user) {
        return finalize_dialogue(bot, dialogue, msg, config, Some(Payload::Home)).await;
    }
    let draft_owner = msg.from.as_ref().context("User context missing")?.id.0;
    restore_recording_wizard_input(&config, draft_owner).await?;

    let user_id = msg.from.as_ref().context("User context missing")?.id.0;
    let has_wizard = config
        .sessions
        .get(&user_id)
        .is_some_and(|session| session.recording_rule_wizard.is_some());
    if !has_wizard {
        return finish_stale_wizard_input(&bot, &dialogue, &msg).await;
    }

    let name = match parse_recording_rule_group_name(msg.text().unwrap_or("")) {
        Ok(name) => name,
        Err(text) => {
            report_input_error(&bot, &msg, text).await?;
            return Ok(());
        }
    };

    let group_id = crate::db::camera_recording_rule_groups::create_group(&name, &config.db).await?;
    if let Some(mut session) = config.sessions.get_mut(&user_id) {
        if let Some(wizard) = session.recording_rule_wizard.as_mut() {
            if !wizard.group_ids.contains(&group_id) {
                wizard.group_ids.push(group_id);
                wizard.group_ids.sort_unstable();
            }
        }
    }

    let group_id_text = group_id.to_string();
    let _ = crate::db::activity_log::log(
        crate::db::activity_log::NewActivity {
            user_id: msg.from.as_ref().map(|user| user.id.0),
            kind: "recording",
            entity_type: "rule_group",
            entity_id: Some(&group_id_text),
            action: "rule_group.create",
            status: "ok",
            message: Some(&name),
        },
        &config.db,
    )
    .await;

    crate::bot::recording_rule_wizard::persist_draft(&config, draft_owner).await?;

    finalize_dialogue(
        bot,
        dialogue,
        msg,
        config,
        Some(Payload::Admin(
            crate::bot::router::AdminPayload::WizardGroups,
        )),
    )
    .await
}

pub async fn handle_add_recording_rule_group_for_edit_input(
    bot: Bot,
    msg: Message,
    config: Arc<AppConfig>,
    dialogue: MyDialogue,
    (room_id, rule_id): (i64, i64),
) -> Result<()> {
    if msg.from.as_ref().map(|u| u.id.0) != Some(config.root_user) {
        return finalize_dialogue(bot, dialogue, msg, config, Some(Payload::Home)).await;
    }

    if reject_recording_rule_room_mismatch(&bot, &msg, &config, room_id, rule_id).await? {
        return finalize_dialogue(
            bot,
            dialogue,
            msg,
            config,
            Some(Payload::Admin(
                crate::bot::router::AdminPayload::RecordingRules { room: room_id },
            )),
        )
        .await;
    }

    let name = match parse_recording_rule_group_name(msg.text().unwrap_or("")) {
        Ok(name) => name,
        Err(text) => {
            report_input_error(&bot, &msg, text).await?;
            return Ok(());
        }
    };

    let group_id = crate::db::camera_recording_rule_groups::create_group(&name, &config.db).await?;
    let added =
        crate::db::camera_recording_rule_groups::add_rule_to_group(rule_id, group_id, &config.db)
            .await?;
    let group_id_text = group_id.to_string();
    let _ = crate::db::activity_log::log(
        crate::db::activity_log::NewActivity {
            user_id: msg.from.as_ref().map(|user| user.id.0),
            kind: "recording",
            entity_type: "rule_group",
            entity_id: Some(&group_id_text),
            action: "rule_group.create",
            status: "ok",
            message: Some(&name),
        },
        &config.db,
    )
    .await;
    if added {
        let activity_message = format!("rule {}", rule_id);
        let _ = crate::db::activity_log::log(
            crate::db::activity_log::NewActivity {
                user_id: msg.from.as_ref().map(|user| user.id.0),
                kind: "recording",
                entity_type: "rule_group",
                entity_id: Some(&group_id_text),
                action: "rule_group.add_rule",
                status: "ok",
                message: Some(&activity_message),
            },
            &config.db,
        )
        .await;
    }

    finalize_dialogue(
        bot,
        dialogue,
        msg,
        config,
        Some(Payload::Admin(
            crate::bot::router::AdminPayload::RecordingRuleEditGroups {
                room: room_id,
                rule: rule_id,
            },
        )),
    )
    .await
}

pub async fn handle_rename_recording_rule_group_input(
    bot: Bot,
    msg: Message,
    config: Arc<AppConfig>,
    dialogue: MyDialogue,
    (room_id, group_id): (Option<i64>, i64),
) -> Result<()> {
    if msg.from.as_ref().map(|u| u.id.0) != Some(config.root_user) {
        return finalize_dialogue(bot, dialogue, msg, config, Some(Payload::Home)).await;
    }

    let name = match parse_recording_rule_group_name(msg.text().unwrap_or("")) {
        Ok(name) => name,
        Err(text) => {
            report_input_error(&bot, &msg, text).await?;
            return Ok(());
        }
    };

    if let Err(error) =
        crate::db::camera_recording_rule_groups::rename_group(group_id, &name, &config.db).await
    {
        report_input_error(&bot, &msg, recording_rule_group_error_text(&error)).await?;
        return Ok(());
    }

    let group_id_text = group_id.to_string();
    let _ = crate::db::activity_log::log(
        crate::db::activity_log::NewActivity {
            user_id: msg.from.as_ref().map(|user| user.id.0),
            kind: "recording",
            entity_type: "rule_group",
            entity_id: Some(&group_id_text),
            action: "rule_group.rename",
            status: "ok",
            message: Some(&name),
        },
        &config.db,
    )
    .await;

    finalize_dialogue(
        bot,
        dialogue,
        msg,
        config,
        Some(recording_rule_group_detail_payload(room_id, group_id)),
    )
    .await
}

pub async fn handle_add_action_group_input(
    bot: Bot,
    msg: Message,
    config: Arc<AppConfig>,
    dialogue: MyDialogue,
) -> Result<()> {
    if msg.from.as_ref().map(|u| u.id.0) != Some(config.root_user) {
        return finalize_dialogue(bot, dialogue, msg, config, Some(Payload::Home)).await;
    }

    let name = match parse_action_group_name(msg.text().unwrap_or("")) {
        Ok(name) => name,
        Err(text) => {
            report_input_error(&bot, &msg, text).await?;
            return Ok(());
        }
    };

    match crate::db::action_groups::create_action_group(&name, &config.db).await {
        Ok(group_id) => {
            let group_id_text = group_id.to_string();
            let _ = crate::db::activity_log::log(
                crate::db::activity_log::NewActivity {
                    user_id: msg.from.as_ref().map(|user| user.id.0),
                    kind: "action_group",
                    entity_type: "action_group",
                    entity_id: Some(&group_id_text),
                    action: "action_group.create",
                    status: "ok",
                    message: Some(&name),
                },
                &config.db,
            )
            .await;
            finalize_dialogue(
                bot,
                dialogue,
                msg,
                config,
                Some(Payload::Admin(AdminPayload::ActionGroupDetail {
                    group: group_id,
                })),
            )
            .await
        }
        Err(error) => report_input_error(&bot, &msg, action_group_error_text(&error)).await,
    }
}

pub async fn handle_rename_action_group_input(
    bot: Bot,
    msg: Message,
    config: Arc<AppConfig>,
    dialogue: MyDialogue,
    group_id: i64,
) -> Result<()> {
    if msg.from.as_ref().map(|u| u.id.0) != Some(config.root_user) {
        return finalize_dialogue(bot, dialogue, msg, config, Some(Payload::Home)).await;
    }

    let name = match parse_action_group_name(msg.text().unwrap_or("")) {
        Ok(name) => name,
        Err(text) => {
            report_input_error(&bot, &msg, text).await?;
            return Ok(());
        }
    };

    match crate::db::action_groups::rename_action_group(group_id, &name, &config.db).await {
        Ok(()) => {
            let group_id_text = group_id.to_string();
            let _ = crate::db::activity_log::log(
                crate::db::activity_log::NewActivity {
                    user_id: msg.from.as_ref().map(|user| user.id.0),
                    kind: "action_group",
                    entity_type: "action_group",
                    entity_id: Some(&group_id_text),
                    action: "action_group.rename",
                    status: "ok",
                    message: Some(&name),
                },
                &config.db,
            )
            .await;
            finalize_dialogue(
                bot,
                dialogue,
                msg,
                config,
                Some(Payload::Admin(AdminPayload::ActionGroupDetail {
                    group: group_id,
                })),
            )
            .await
        }
        Err(error) => report_input_error(&bot, &msg, action_group_error_text(&error)).await,
    }
}

pub async fn handle_ha_native_alias_input(
    bot: Bot,
    msg: Message,
    config: Arc<AppConfig>,
    dialogue: MyDialogue,
    target_id: i64,
) -> Result<()> {
    if msg.from.as_ref().map(|u| u.id.0) != Some(config.root_user) {
        return finalize_dialogue(bot, dialogue, msg, config, Some(Payload::Home)).await;
    }

    let name = match parse_action_group_name(msg.text().unwrap_or("")) {
        Ok(name) => name,
        Err(text) => {
            report_input_error(&bot, &msg, text).await?;
            return Ok(());
        }
    };

    crate::db::action_groups::set_ha_native_target_alias(target_id, &name, &config.db).await?;
    let target_id_text = target_id.to_string();
    let _ = crate::db::activity_log::log(
        crate::db::activity_log::NewActivity {
            user_id: msg.from.as_ref().map(|user| user.id.0),
            kind: "ha_native_target",
            entity_type: "ha_native_target",
            entity_id: Some(&target_id_text),
            action: "ha_native_target.alias_update",
            status: "ok",
            message: Some(&name),
        },
        &config.db,
    )
    .await;

    finalize_dialogue(
        bot,
        dialogue,
        msg,
        config,
        Some(Payload::Admin(AdminPayload::HaNativeActionDetail {
            action: target_id,
        })),
    )
    .await
}

pub async fn handle_add_action_schedule_time_input(
    bot: Bot,
    msg: Message,
    config: Arc<AppConfig>,
    dialogue: MyDialogue,
    (target, command): (
        crate::db::action_groups::ActionTargetRef,
        crate::db::action_groups::ActionScheduleCommand,
    ),
) -> Result<()> {
    if msg.from.as_ref().map(|u| u.id.0) != Some(config.root_user) {
        return finalize_dialogue(bot, dialogue, msg, config, Some(Payload::Home)).await;
    }

    let time_minute = match crate::db::action_groups::parse_time_minute(msg.text().unwrap_or("")) {
        Ok(value) => value,
        Err(error) => {
            report_input_error(&bot, &msg, error.to_string()).await?;
            return Ok(());
        }
    };

    let data = db::schedule_drafts::ScheduleDraft {
        target,
        command,
        time_minute: Some(time_minute),
        days_mask: 127,
        enabled: false,
        existing: None,
    };
    let draft = db::ui_drafts::create(
        config.root_user,
        db::schedule_drafts::KIND,
        &serde_json::to_string(&data)?,
        config.session_ttl_hours,
        &config.db,
    )
    .await?;
    finalize_dialogue(
        bot,
        dialogue,
        msg,
        config,
        Some(Payload::Schedule(
            super::schedule_drafts::SchedulePayload::Review { id: draft.id },
        )),
    )
    .await
}

pub async fn handle_edit_action_schedule_time_input(
    bot: Bot,
    msg: Message,
    config: Arc<AppConfig>,
    dialogue: MyDialogue,
    (target, schedule_id): (crate::db::action_groups::ActionTargetRef, i64),
) -> Result<()> {
    if msg.from.as_ref().map(|u| u.id.0) != Some(config.root_user) {
        return finalize_dialogue(bot, dialogue, msg, config, Some(Payload::Home)).await;
    }

    let time_minute = match db::action_groups::parse_time_minute(msg.text().unwrap_or("")) {
        Ok(value) => value,
        Err(error) => {
            report_input_error(&bot, &msg, error.to_string()).await?;
            return Ok(());
        }
    };
    let mut data =
        db::schedule_drafts::ScheduleDraft::from_existing(schedule_id, target, &config.db).await?;
    data.time_minute = Some(time_minute);
    let draft = db::ui_drafts::create(
        config.root_user,
        db::schedule_drafts::KIND,
        &serde_json::to_string(&data)?,
        config.session_ttl_hours,
        &config.db,
    )
    .await?;
    finalize_dialogue(
        bot,
        dialogue,
        msg,
        config,
        Some(Payload::Schedule(
            super::schedule_drafts::SchedulePayload::Review { id: draft.id },
        )),
    )
    .await
}

pub async fn handle_recording_rule_wizard_source_value_input(
    bot: Bot,
    msg: Message,
    config: Arc<AppConfig>,
    dialogue: MyDialogue,
    mode: crate::bot::recording_rule_wizard::WizardTriggerMode,
) -> Result<()> {
    if msg.from.as_ref().map(|u| u.id.0) != Some(config.root_user) {
        return finalize_dialogue(bot, dialogue, msg, config, Some(Payload::Home)).await;
    }
    let draft_owner = msg.from.as_ref().context("User context missing")?.id.0;
    restore_recording_wizard_input(&config, draft_owner).await?;
    if let Some(mut session) = config.sessions.get_mut(&draft_owner) {
        if let Some(wizard) = session.recording_rule_wizard.as_mut() {
            wizard.pending_input = Some(msg.text().unwrap_or("").to_owned());
        }
    }
    crate::bot::recording_rule_wizard::persist_draft(&config, draft_owner).await?;

    let value =
        match crate::bot::recording_rule_wizard::source_threshold_value(msg.text().unwrap_or("")) {
            Ok(value) => value,
            Err(text) => {
                report_input_error(&bot, &msg, text).await?;
                return Ok(());
            }
        };

    let user_id = msg.from.as_ref().context("User context missing")?.id.0;
    let updated = {
        if let Some(mut session) = config.sessions.get_mut(&user_id) {
            if let Some(wizard) = session.recording_rule_wizard.as_mut() {
                wizard.set_source_mode(mode, Some(value));
                true
            } else {
                false
            }
        } else {
            false
        }
    };
    if !updated {
        return finish_stale_wizard_input(&bot, &dialogue, &msg).await;
    }

    if let Some(mut session) = config.sessions.get_mut(&draft_owner) {
        if let Some(wizard) = session.recording_rule_wizard.as_mut() {
            wizard.pending_input = None;
        }
    }
    crate::bot::recording_rule_wizard::persist_draft(&config, draft_owner).await?;

    finalize_dialogue(
        bot,
        dialogue,
        msg,
        config,
        Some(Payload::Admin(
            crate::bot::router::AdminPayload::WizardConditions,
        )),
    )
    .await
}

pub async fn handle_recording_rule_wizard_active_time_input(
    bot: Bot,
    msg: Message,
    config: Arc<AppConfig>,
    dialogue: MyDialogue,
) -> Result<()> {
    if msg.from.as_ref().map(|u| u.id.0) != Some(config.root_user) {
        return finalize_dialogue(bot, dialogue, msg, config, Some(Payload::Home)).await;
    }
    let draft_owner = msg.from.as_ref().context("User context missing")?.id.0;
    restore_recording_wizard_input(&config, draft_owner).await?;
    if let Some(mut session) = config.sessions.get_mut(&draft_owner) {
        if let Some(wizard) = session.recording_rule_wizard.as_mut() {
            wizard.pending_input = Some(msg.text().unwrap_or("").to_owned());
        }
    }
    crate::bot::recording_rule_wizard::persist_draft(&config, draft_owner).await?;

    let active_time =
        match crate::db::camera_recording_rules::parse_active_time_window(msg.text().unwrap_or(""))
        {
            Ok(active_time) => active_time,
            Err(text) => {
                report_input_error(&bot, &msg, text).await?;
                return Ok(());
            }
        };

    let user_id = msg.from.as_ref().context("User context missing")?.id.0;
    let updated = {
        if let Some(mut session) = config.sessions.get_mut(&user_id) {
            if let Some(wizard) = session.recording_rule_wizard.as_mut() {
                wizard.active_time = crate::db::camera_recording_rules::RecordingRuleActiveTime {
                    days_mask: wizard.active_time.days_mask,
                    ..active_time
                };
                true
            } else {
                false
            }
        } else {
            false
        }
    };
    if !updated {
        return finish_stale_wizard_input(&bot, &dialogue, &msg).await;
    }

    if let Some(mut session) = config.sessions.get_mut(&draft_owner) {
        if let Some(wizard) = session.recording_rule_wizard.as_mut() {
            wizard.pending_input = None;
        }
    }
    crate::bot::recording_rule_wizard::persist_draft(&config, draft_owner).await?;

    finalize_dialogue(
        bot,
        dialogue,
        msg,
        config,
        Some(Payload::Admin(AdminPayload::WizardGroups)),
    )
    .await
}

pub async fn handle_recording_rule_wizard_condition_value_input(
    bot: Bot,
    msg: Message,
    config: Arc<AppConfig>,
    dialogue: MyDialogue,
) -> Result<()> {
    if msg.from.as_ref().map(|u| u.id.0) != Some(config.root_user) {
        return finalize_dialogue(bot, dialogue, msg, config, Some(Payload::Home)).await;
    }
    let draft_owner = msg.from.as_ref().context("User context missing")?.id.0;
    restore_recording_wizard_input(&config, draft_owner).await?;
    if let Some(mut session) = config.sessions.get_mut(&draft_owner) {
        if let Some(wizard) = session.recording_rule_wizard.as_mut() {
            wizard.pending_input = Some(msg.text().unwrap_or("").to_owned());
        }
    }
    crate::bot::recording_rule_wizard::persist_draft(&config, draft_owner).await?;

    let user_id = msg.from.as_ref().context("User context missing")?.id.0;
    let pending = config
        .sessions
        .get(&user_id)
        .and_then(|session| session.recording_rule_wizard.clone())
        .and_then(|wizard| wizard.pending_condition);
    let Some(pending) = pending else {
        return finish_stale_wizard_input(&bot, &dialogue, &msg).await;
    };
    let Some(operator) = pending.operator else {
        return finish_stale_wizard_input(&bot, &dialogue, &msg).await;
    };
    let Some(candidate) =
        crate::db::devices::get_recording_wizard_candidate(pending.device_id, &config.db).await?
    else {
        return finalize_dialogue(
            bot,
            dialogue,
            msg,
            config,
            Some(Payload::Admin(
                crate::bot::router::AdminPayload::WizardConditions,
            )),
        )
        .await;
    };

    let condition = match crate::bot::recording_rule_wizard::condition_from_input(
        &candidate.entity_id,
        operator,
        msg.text().unwrap_or(""),
    ) {
        Ok(condition) => condition,
        Err(text) => {
            report_input_error(&bot, &msg, text).await?;
            return Ok(());
        }
    };

    let updated = {
        if let Some(mut session) = config.sessions.get_mut(&user_id) {
            if let Some(wizard) = session.recording_rule_wizard.as_mut() {
                wizard.add_extra_condition(condition);
                wizard.pending_condition = None;
                true
            } else {
                false
            }
        } else {
            false
        }
    };
    if !updated {
        return finish_stale_wizard_input(&bot, &dialogue, &msg).await;
    }

    if let Some(mut session) = config.sessions.get_mut(&draft_owner) {
        if let Some(wizard) = session.recording_rule_wizard.as_mut() {
            wizard.pending_input = None;
        }
    }
    crate::bot::recording_rule_wizard::persist_draft(&config, draft_owner).await?;

    finalize_dialogue(
        bot,
        dialogue,
        msg,
        config,
        Some(Payload::Admin(
            crate::bot::router::AdminPayload::WizardConditions,
        )),
    )
    .await
}

pub async fn handle_edit_recording_rule_number_input(
    bot: Bot,
    msg: Message,
    config: Arc<AppConfig>,
    dialogue: MyDialogue,
    (room_id, rule_id, field): (i64, i64, RecordingRuleEditField),
) -> Result<()> {
    if msg.from.as_ref().map(|u| u.id.0) != Some(config.root_user) {
        return finalize_dialogue(bot, dialogue, msg, config, Some(Payload::Home)).await;
    }

    if reject_recording_rule_room_mismatch(&bot, &msg, &config, room_id, rule_id).await? {
        return finalize_dialogue(
            bot,
            dialogue,
            msg,
            config,
            Some(Payload::Admin(
                crate::bot::router::AdminPayload::RecordingRules { room: room_id },
            )),
        )
        .await;
    }

    let (min, max) = recording_rule_edit_field_bounds(&config, field);
    let value = match parse_range(msg.text().unwrap_or("").trim(), field.title(), min, max) {
        Ok(value) => i64::from(value),
        Err(text) => {
            report_input_error(&bot, &msg, text).await?;
            return Ok(());
        }
    };

    let (tail_seconds, max_segment_seconds, cooldown_s, retention_days) = match field {
        RecordingRuleEditField::TailSeconds => (Some(value), None, None, None),
        RecordingRuleEditField::MaxSegmentSeconds => (None, Some(value), None, None),
        RecordingRuleEditField::CooldownSeconds => (None, None, Some(value), None),
        RecordingRuleEditField::RetentionDays => (None, None, None, Some(value)),
    };

    crate::db::camera_recording_rules::update_rule_recording_options(
        rule_id,
        tail_seconds,
        max_segment_seconds,
        cooldown_s,
        retention_days,
        &config.db,
    )
    .await?;

    finalize_dialogue(
        bot,
        dialogue,
        msg,
        config,
        Some(Payload::Admin(
            crate::bot::router::AdminPayload::RecordingRuleEditMenu {
                room: room_id,
                rule: rule_id,
            },
        )),
    )
    .await
}

pub async fn handle_edit_recording_rule_active_time_input(
    bot: Bot,
    msg: Message,
    config: Arc<AppConfig>,
    dialogue: MyDialogue,
    (room_id, rule_id): (i64, i64),
) -> Result<()> {
    if msg.from.as_ref().map(|u| u.id.0) != Some(config.root_user) {
        return finalize_dialogue(bot, dialogue, msg, config, Some(Payload::Home)).await;
    }

    if reject_recording_rule_room_mismatch(&bot, &msg, &config, room_id, rule_id).await? {
        return finalize_dialogue(
            bot,
            dialogue,
            msg,
            config,
            Some(Payload::Admin(AdminPayload::RecordingRules {
                room: room_id,
            })),
        )
        .await;
    }

    let mut active_time =
        match crate::db::camera_recording_rules::parse_active_time_window(msg.text().unwrap_or(""))
        {
            Ok(active_time) => active_time,
            Err(text) => {
                report_input_error(&bot, &msg, text).await?;
                return Ok(());
            }
        };

    if let Some(rule) = crate::db::camera_recording_rules::get_rule(rule_id, &config.db).await? {
        let current = rule.active_time();
        if current.enabled && crate::db::camera_recording_rules::active_time_is_valid(current) {
            active_time.days_mask = current.days_mask;
        }
    }

    crate::db::camera_recording_rules::update_rule_active_time(rule_id, active_time, &config.db)
        .await?;

    let rule_id_text = rule_id.to_string();
    let message = format!(
        "{}-{} mask={}",
        crate::db::camera_recording_rules::format_minute(active_time.from_minute),
        crate::db::camera_recording_rules::format_minute(active_time.to_minute),
        active_time.days_mask
    );
    let _ = crate::db::activity_log::log(
        crate::db::activity_log::NewActivity {
            user_id: msg.from.as_ref().map(|user| user.id.0),
            kind: "recording",
            entity_type: "recording_rule",
            entity_id: Some(&rule_id_text),
            action: "recording_rule.active_time_update",
            status: "ok",
            message: Some(&message),
        },
        &config.db,
    )
    .await;

    finalize_dialogue(
        bot,
        dialogue,
        msg,
        config,
        Some(Payload::Admin(AdminPayload::RecordingRuleEditActiveTime {
            room: room_id,
            rule: rule_id,
        })),
    )
    .await
}

pub async fn handle_edit_recording_rule_condition_value_input(
    bot: Bot,
    msg: Message,
    config: Arc<AppConfig>,
    dialogue: MyDialogue,
    (room_id, rule_id, device_id, operator): (
        i64,
        i64,
        i64,
        crate::db::camera_recording_rules::ConditionOperator,
    ),
) -> Result<()> {
    if msg.from.as_ref().map(|u| u.id.0) != Some(config.root_user) {
        return finalize_dialogue(bot, dialogue, msg, config, Some(Payload::Home)).await;
    }

    if reject_recording_rule_room_mismatch(&bot, &msg, &config, room_id, rule_id).await? {
        return finalize_dialogue(
            bot,
            dialogue,
            msg,
            config,
            Some(Payload::Admin(
                crate::bot::router::AdminPayload::RecordingRules { room: room_id },
            )),
        )
        .await;
    }

    let Some(candidate) =
        crate::db::devices::get_recording_wizard_candidate(device_id, &config.db).await?
    else {
        return finalize_dialogue(
            bot,
            dialogue,
            msg,
            config,
            Some(Payload::Admin(
                crate::bot::router::AdminPayload::RecordingRuleEditSensors {
                    room: room_id,
                    rule: rule_id,
                },
            )),
        )
        .await;
    };

    let condition = match crate::bot::recording_rule_wizard::condition_from_input(
        &candidate.entity_id,
        operator,
        msg.text().unwrap_or(""),
    ) {
        Ok(condition) => condition,
        Err(text) => {
            report_input_error(&bot, &msg, text).await?;
            return Ok(());
        }
    };

    crate::db::camera_recording_rules::add_condition(
        crate::db::camera_recording_rules::NewRecordingCondition {
            rule_id,
            entity_id: &condition.entity_id,
            operator: condition.operator,
            from_state: condition.from_state.as_deref(),
            to_state: condition.to_state.as_deref(),
            value: condition.value.as_deref(),
        },
        &config.db,
    )
    .await?;

    finalize_dialogue(
        bot,
        dialogue,
        msg,
        config,
        Some(Payload::Admin(
            crate::bot::router::AdminPayload::RecordingRuleEditSensors {
                room: room_id,
                rule: rule_id,
            },
        )),
    )
    .await
}

pub async fn handle_edit_recording_rule_input(
    bot: Bot,
    msg: Message,
    config: Arc<AppConfig>,
    dialogue: MyDialogue,
    (room_id, rule_id): (i64, i64),
) -> Result<()> {
    if msg.from.as_ref().map(|u| u.id.0) != Some(config.root_user) {
        return finalize_dialogue(bot, dialogue, msg, config, Some(Payload::Home)).await;
    }

    if reject_recording_rule_room_mismatch(&bot, &msg, &config, room_id, rule_id).await? {
        return finalize_dialogue(
            bot,
            dialogue,
            msg,
            config,
            Some(Payload::Admin(
                crate::bot::router::AdminPayload::RecordingRules { room: room_id },
            )),
        )
        .await;
    }

    match parse_recording_rule_input(
        msg.text().unwrap_or(""),
        config.camera_recording_max_tail_seconds,
        config.camera_recording_max_segment_seconds,
    ) {
        Ok(input) => {
            let cameras = crate::db::cameras::list_room_cameras(room_id, &config.db).await?;
            if !cameras.iter().any(|camera| camera.id == input.camera_id) {
                let err_msg = bot
                    .send_message(
                        msg.chat.id,
                        "Ошибка: камера не принадлежит выбранной комнате.",
                    )
                    .await?;
                crate::bot::utils::spawn_delayed_delete(bot.clone(), msg.chat.id, err_msg.id, 8);
                return finalize_dialogue(bot, dialogue, msg, config, None).await;
            }

            let conditions = input
                .conditions
                .iter()
                .map(
                    |condition| crate::db::camera_recording_rules::NewRecordingCondition {
                        rule_id,
                        entity_id: &condition.entity_id,
                        operator: condition.operator,
                        from_state: condition.from_state.as_deref(),
                        to_state: condition.to_state.as_deref(),
                        value: condition.value.as_deref(),
                    },
                )
                .collect::<Vec<_>>();
            let existing_rule = crate::db::camera_recording_rules::get_rule(rule_id, &config.db)
                .await?
                .context("Recording rule not found")?;

            crate::db::camera_recording_rules::update_rule_replace_conditions(
                rule_id,
                crate::db::camera_recording_rules::NewRecordingRule {
                    name: &input.name,
                    camera_id: input.camera_id,
                    condition_logic: input.logic,
                    tail_seconds: i64::from(input.tail_seconds),
                    max_segment_seconds: i64::from(input.max_segment_seconds),
                    cooldown_s: i64::from(input.cooldown_s),
                    retention_days: i64::from(input.retention_days),
                    pre_roll_enabled: existing_rule.pre_roll_enabled(),
                    pre_roll_seconds: existing_rule.normalized_pre_roll_seconds(),
                },
                &conditions,
                &config.db,
            )
            .await?;

            finalize_dialogue(
                bot,
                dialogue,
                msg,
                config,
                Some(Payload::Admin(
                    crate::bot::router::AdminPayload::RecordingRuleDetail {
                        room: room_id,
                        rule: rule_id,
                    },
                )),
            )
            .await
        }
        Err(text) => {
            let err_msg = bot.send_message(msg.chat.id, text).await?;
            crate::bot::utils::spawn_delayed_delete(bot.clone(), msg.chat.id, err_msg.id, 10);
            finalize_dialogue(bot, dialogue, msg, config, None).await
        }
    }
}

async fn reject_recording_rule_room_mismatch(
    bot: &Bot,
    msg: &Message,
    config: &Arc<AppConfig>,
    room_id: i64,
    rule_id: i64,
) -> Result<bool> {
    let exists = crate::db::camera_recording_rules::get_rule_for_room(rule_id, room_id, &config.db)
        .await?
        .is_some();
    if exists {
        return Ok(false);
    }

    let err_msg = bot
        .send_message(
            msg.chat.id,
            "Ошибка: правило не найдено или не принадлежит выбранной комнате.",
        )
        .await?;
    crate::bot::utils::spawn_delayed_delete(bot.clone(), msg.chat.id, err_msg.id, 8);
    Ok(true)
}

fn parse_user_id(msg: &Message) -> std::result::Result<u64, &'static str> {
    let text = msg.text().unwrap_or("").trim();
    text.parse::<u64>()
        .map_err(|_| "Ошибка: введите числовой Telegram ID.")
        .and_then(|id| {
            if id == 0 {
                Err("Ошибка: Telegram ID не может быть 0.")
            } else {
                Ok(id)
            }
        })
}

fn parse_recording_rule_group_name(text: &str) -> std::result::Result<String, String> {
    let name = text.trim();
    if name.is_empty() {
        return Err("Ошибка: название группы не должно быть пустым.".to_string());
    }
    if name.chars().count() > 40 {
        return Err("Ошибка: название группы должно быть не длиннее 40 символов.".to_string());
    }
    Ok(name.to_string())
}

fn parse_action_group_name(text: &str) -> std::result::Result<String, String> {
    let name = text.trim();
    if name.is_empty() {
        return Err("Ошибка: название не должно быть пустым.".to_string());
    }
    if name.chars().count() > 80 {
        return Err("Ошибка: название должно быть не длиннее 80 символов.".to_string());
    }
    Ok(name.to_string())
}

fn action_group_error_text(error: &anyhow::Error) -> String {
    let text = error.to_string();
    if text.contains("UNIQUE constraint failed") || text.contains("already exists") {
        "Ошибка: группа с таким названием уже есть.".to_string()
    } else {
        format!("Ошибка: не удалось сохранить: {}", text)
    }
}

fn recording_rule_group_error_text(error: &anyhow::Error) -> String {
    let text = error.to_string();
    if text.contains("already exists") || text.contains("UNIQUE constraint failed") {
        "Ошибка: группа с таким названием уже есть.".to_string()
    } else if text.contains("not found") {
        "Ошибка: группа не найдена.".to_string()
    } else {
        format!("Ошибка: не удалось сохранить группу: {}", text)
    }
}

fn recording_rule_group_detail_payload(room_id: Option<i64>, group_id: i64) -> Payload {
    Payload::Admin(match room_id {
        Some(room) => AdminPayload::RecordingRuleGroupDetailForRoom {
            room,
            group: group_id,
        },
        None => AdminPayload::RecordingRuleGroupDetail { group: group_id },
    })
}

#[derive(Debug)]
struct CameraInput {
    name: String,
    stream_url: String,
    snapshot_url: Option<String>,
    clip_seconds: u32,
}

fn parse_camera_input(
    text: &str,
    default_clip_seconds: u32,
) -> std::result::Result<CameraInput, String> {
    let parts: Vec<String> = text
        .lines()
        .flat_map(|line| line.split(';'))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .collect();

    if parts.len() < 2 {
        return Err(camera_input_help(default_clip_seconds));
    }

    let name = parts[0].clone();
    let stream_url = parts[1].clone();

    if name.len() > 80 {
        return Err("Название камеры должно быть не длиннее 80 символов.".to_string());
    }

    if !is_supported_stream_url(&stream_url) {
        return Err(
            "RTSP URL должен начинаться с rtsp://, rtsps://, http:// или https://.".to_string(),
        );
    }

    let clip_seconds = match parts.get(2) {
        Some(value) => value
            .parse::<u32>()
            .map_err(|_| "Интервал видео должен быть числом секунд.".to_string())?,
        None => default_clip_seconds,
    };

    if !(1..=120).contains(&clip_seconds) {
        return Err("Интервал видео должен быть от 1 до 120 секунд.".to_string());
    }

    let snapshot_url = parts.get(3).cloned();
    if let Some(snapshot_url) = snapshot_url.as_deref() {
        if !is_supported_snapshot_url(snapshot_url) {
            return Err("Snapshot URL должен начинаться с http:// или https://.".to_string());
        }
    }

    Ok(CameraInput {
        name,
        stream_url,
        snapshot_url,
        clip_seconds,
    })
}

fn is_supported_stream_url(value: &str) -> bool {
    value.starts_with("rtsp://")
        || value.starts_with("rtsps://")
        || value.starts_with("http://")
        || value.starts_with("https://")
}

fn is_supported_snapshot_url(value: &str) -> bool {
    value.starts_with("http://") || value.starts_with("https://")
}

fn camera_input_help(default_clip_seconds: u32) -> String {
    format!(
        "Ошибка: введите минимум название и RTSP URL.\n\nФормат:\nНазвание\nRTSP URL\nИнтервал видео в секундах\nSnapshot URL необязательно\n\nПример:\nВход\nrtsp://user:pass@192.168.1.50:554/stream1\n{}",
        default_clip_seconds
    )
}

#[derive(Debug)]
struct RecordingRuleInput {
    name: String,
    camera_id: i64,
    logic: crate::db::camera_recording_rules::ConditionLogic,
    conditions: Vec<RecordingConditionInput>,
    tail_seconds: u32,
    max_segment_seconds: u32,
    cooldown_s: u32,
    retention_days: u32,
}

#[derive(Debug)]
struct RecordingConditionInput {
    entity_id: String,
    operator: crate::db::camera_recording_rules::ConditionOperator,
    from_state: Option<String>,
    to_state: Option<String>,
    value: Option<String>,
}

fn apply_recording_rule_input_to_wizard(
    wizard: &mut crate::bot::recording_rule_wizard::RecordingRuleWizard,
    input: RecordingRuleInput,
    conditions: Vec<crate::bot::recording_rule_wizard::WizardCondition>,
) {
    wizard.name_touched |= wizard.name.as_deref() != Some(input.name.as_str());
    wizard.name = Some(input.name);
    wizard.camera_id = Some(input.camera_id);
    wizard.logic_touched |= wizard.condition_logic != input.logic;
    wizard.condition_logic = input.logic;
    wizard.custom_conditions = Some(conditions);
    wizard.tail_seconds = Some(input.tail_seconds);
    wizard.max_segment_seconds = Some(input.max_segment_seconds);
    wizard.cooldown_touched |= wizard.cooldown_s != Some(input.cooldown_s);
    wizard.cooldown_s = Some(input.cooldown_s);
    wizard.retention_days = Some(input.retention_days);
    wizard.raw_text = None;
    wizard.editing_text = false;
    wizard.step = Payload::Admin(AdminPayload::WizardConfirmGroups).to_string();
}

fn parse_recording_rule_input(
    text: &str,
    max_tail_seconds: u32,
    max_segment_seconds_limit: u32,
) -> std::result::Result<RecordingRuleInput, String> {
    let normalized = extract_recording_rule_block(text);
    let lines = normalized
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect::<Vec<_>>();

    if lines.len() < 8 {
        return Err(recording_rule_input_help());
    }

    let numbers_start = lines.len() - 4;
    let name = lines[0].clone();
    let camera_id = lines[1]
        .parse::<i64>()
        .map_err(|_| "ID камеры должен быть числом.".to_string())?;
    let logic = match lines[2].to_lowercase().as_str() {
        "all" | "и" => crate::db::camera_recording_rules::ConditionLogic::All,
        "any" | "или" => crate::db::camera_recording_rules::ConditionLogic::Any,
        _ => return Err("Логика должна быть any/all или И/ИЛИ.".to_string()),
    };

    let mut conditions = Vec::new();
    for (index, line) in lines[3..numbers_start].iter().enumerate() {
        conditions.push(
            parse_recording_condition(line)
                .map_err(|error| format!("Строка {}: {}", index + 4, error))?,
        );
    }

    if conditions.is_empty() {
        return Err("Нужно добавить хотя бы одно условие.".to_string());
    }

    let tail_seconds = parse_range(&lines[numbers_start], "Tail seconds", 5, max_tail_seconds)?;
    let max_segment_seconds = parse_range(
        &lines[numbers_start + 1],
        "Max segment seconds",
        30,
        max_segment_seconds_limit,
    )?;
    let cooldown_s = parse_range(&lines[numbers_start + 2], "Cooldown", 0, 86400)?;
    let retention_days = parse_range(&lines[numbers_start + 3], "Retention days", 1, 365)?;

    Ok(RecordingRuleInput {
        name,
        camera_id,
        logic,
        conditions,
        tail_seconds,
        max_segment_seconds,
        cooldown_s,
        retention_days,
    })
}

fn extract_recording_rule_block(text: &str) -> String {
    let mut use_tail = false;
    let mut lines = Vec::new();

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.contains("Текст правила")
            || trimmed.contains("Отправьте исправленный блок")
            || trimmed.contains("Скопируйте блок")
            || trimmed.contains("Текст правила: скопируйте блок")
        {
            use_tail = true;
            lines.clear();
            continue;
        }

        if use_tail {
            if trimmed.starts_with("Чтобы изменить")
                || trimmed.starts_with("────────────────")
                || trimmed.starts_with("Обновлено:")
            {
                break;
            }
            lines.push(line);
        }
    }

    if use_tail {
        lines.join("\n")
    } else {
        text.to_string()
    }
}

fn parse_recording_condition(line: &str) -> std::result::Result<RecordingConditionInput, String> {
    let parts = line.split(';').map(str::trim).collect::<Vec<_>>();
    if parts.len() < 2 {
        return Err(format!("Некорректное условие: {}", line));
    }

    let operator = match parts[1] {
        "changed_to" => crate::db::camera_recording_rules::ConditionOperator::ChangedTo,
        "changed_from_to" => crate::db::camera_recording_rules::ConditionOperator::ChangedFromTo,
        "is" => crate::db::camera_recording_rules::ConditionOperator::Is,
        "is_not" => crate::db::camera_recording_rules::ConditionOperator::IsNot,
        "contains" => crate::db::camera_recording_rules::ConditionOperator::Contains,
        "above" => crate::db::camera_recording_rules::ConditionOperator::Above,
        "below" => crate::db::camera_recording_rules::ConditionOperator::Below,
        other => return Err(format!("Неизвестный оператор: {}", other)),
    };

    Ok(RecordingConditionInput {
        entity_id: parts[0].to_string(),
        operator,
        from_state: non_empty_part(parts.get(2).copied()),
        to_state: non_empty_part(parts.get(3).copied()),
        value: non_empty_part(parts.get(4).copied()),
    })
}

fn non_empty_part(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty() && *value != "*")
        .map(ToOwned::to_owned)
}

fn parse_range(value: &str, label: &str, min: u32, max: u32) -> std::result::Result<u32, String> {
    let parsed = value
        .parse::<u32>()
        .map_err(|_| format!("{} должен быть числом.", label))?;
    if !(min..=max).contains(&parsed) {
        return Err(format!("{} должен быть от {} до {}.", label, min, max));
    }
    Ok(parsed)
}

fn recording_rule_edit_field_bounds(
    config: &AppConfig,
    field: RecordingRuleEditField,
) -> (u32, u32) {
    match field {
        RecordingRuleEditField::TailSeconds => (5, config.camera_recording_max_tail_seconds),
        RecordingRuleEditField::MaxSegmentSeconds => {
            (30, config.camera_recording_max_segment_seconds)
        }
        RecordingRuleEditField::CooldownSeconds => (0, 86_400),
        RecordingRuleEditField::RetentionDays => (1, 365),
    }
}

fn recording_rule_input_help() -> String {
    "Ошибка: заполните правило в формате:\nНазвание\nID камеры\nany/all\nentity_id;operator;from;to;value\nTail seconds\nMax segment seconds\nCooldown seconds\nRetention days".to_string()
}

async fn report_input_error(bot: &Bot, msg: &Message, text: String) -> Result<()> {
    let err_msg = bot.send_message(msg.chat.id, text).await?;
    crate::bot::utils::spawn_delayed_delete(bot.clone(), msg.chat.id, err_msg.id, 8);
    let _ = bot.delete_message(msg.chat.id, msg.id).await;
    Ok(())
}

async fn finish_stale_wizard_input(bot: &Bot, dialogue: &MyDialogue, msg: &Message) -> Result<()> {
    dialogue.exit().await?;
    let _ = bot.delete_message(msg.chat.id, msg.id).await;
    let notice = bot
        .send_message(
            msg.chat.id,
            "Сессия мастера устарела. Откройте мастер заново.",
        )
        .await?;
    crate::bot::utils::spawn_delayed_delete(bot.clone(), msg.chat.id, notice.id, 8);
    Ok(())
}

/// Завершает диалог, очищает чат и обновляет интерфейс.
/// Соответствует Google Style Guide: инкапсуляция побочных эффектов и атомарная работа с памятью.
async fn finalize_dialogue(
    bot: Bot,
    dialog_manager: MyDialogue,
    incoming_msg: Message,
    app_config: Arc<AppConfig>,
    explicit_payload: Option<Payload>, // Новый контекст (если есть)
) -> Result<()> {
    let user_id = incoming_msg
        .from
        .as_ref()
        .context("User context missing")?
        .id
        .0;
    let chat_id = incoming_msg.chat.id;

    close_input_form(&app_config, user_id, &dialog_manager).await?;

    // 2. Удаляем сообщение пользователя (Cleanup)
    let _ = bot.delete_message(chat_id, incoming_msg.id).await;

    // 3. БЕЗОПАСНОЕ ИЗВЛЕЧЕНИЕ ДАННЫХ (Scoped Lock)
    // Мы ограничиваем время жизни блокировки DashMap этим блоком { }
    let (message_id, context_str) = {
        let session = app_config
            .sessions
            .get(&user_id)
            .context("Session expired during input")?;

        let mid = MessageId(session.last_menu_id);

        // Если передан новый payload - используем его, иначе берем старый из базы
        let ctx = match explicit_payload {
            Some(p) => p.to_string(),
            None => session.current_context.clone(),
        };

        (mid, ctx)
    }; // <-- Блокировка DashMap автоматически снимается ЗДЕСЬ (Drop)

    // 4. Обновляем UI (Теперь .await безопасен, так как лок отпущен)
    render_current_view(
        &bot,
        &app_config,
        user_id,
        chat_id,
        message_id,
        &context_str,
    )
    .await?;

    Ok(())
}

#[cfg(test)]
#[path = "video_delivery_tests.rs"]
mod video_delivery_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn snapshot_photo_upload_checks_byte_limit_before_dimensions() {
        use crate::core::cameras::{validate_telegram_photo, TELEGRAM_PHOTO_UPLOAD_LIMIT_BYTES};

        let error = validate_telegram_photo(vec![0; TELEGRAM_PHOTO_UPLOAD_LIMIT_BYTES + 1])
            .await
            .unwrap_err();
        assert!(error.to_string().contains("10 МБ"));
    }

    #[tokio::test]
    async fn wide_camera_frame_is_prepared_for_classic_camera_and_background_delivery() -> Result<()>
    {
        use std::io::Cursor;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let _pool_test = crate::core::cameras::NATIVE_POOL_TEST_LOCK.lock().await;
        let config = crate::test_support::config().await;
        let user = config.root_user;
        let chat = ChatId(i64::try_from(user)?);
        db::add_user(user, &config.db).await?;
        let generation = db::admission_generation(user, &config.db).await?.unwrap();
        db::record_user_activity(user, &generation, Utc::now(), &config.db).await?;
        db::interface::set(user, db::interface::InterfaceMode::Classic, &config.db).await?;
        db::rooms::sync_rooms_from_ha("test", "Camera test", &config.db).await?;

        let image = image::RgbImage::from_pixel(4096, 125, image::Rgb([12, 180, 34]));
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image).write_to(&mut png, image::ImageFormat::Png)?;
        let png = png.into_inner();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let snapshot_url = format!("http://{}/snapshot", listener.local_addr()?);
        let source = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await?;
                let mut request = [0; 4096];
                anyhow::ensure!(socket.read(&mut request).await? > 0, "Empty camera request");
                let headers = format!("HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", png.len());
                socket.write_all(headers.as_bytes()).await?;
                socket.write_all(&png).await?;
            }
            Ok::<_, anyhow::Error>(())
        });
        let camera = db::cameras::add_manual_camera(
            db::cameras::NewCamera {
                name: "Panorama",
                room_id: 1,
                stream_url: "rtsp://unused.invalid",
                snapshot_url: Some(&snapshot_url),
                clip_seconds: 5,
            },
            &config.db,
        )
        .await?;
        db::settings::set_i64(db::settings::UI_BACKGROUND_CAMERA_ID, camera, &config.db).await?;
        let detail = Payload::Camera(CameraPayload::CameraDetail { id: camera });
        let mut view = router(detail.clone(), user, config.clone()).await?;
        if view.image.as_deref() == Some(crate::bot::utils::UI_PLACEHOLDER_BYTES) {
            // A cold render may show the placeholder while the snapshot is still in flight.
            tokio::time::timeout(StdDuration::from_secs(5), async {
                loop {
                    {
                        let cache = config.camera_snapshot_cache.lock().await;
                        let snapshot = cache
                            .get(&camera)
                            .context("Camera capture was not started")?;
                        if !snapshot.refreshing {
                            anyhow::ensure!(
                                snapshot.bytes.is_some(),
                                "Camera capture failed: {}",
                                snapshot
                                    .last_error
                                    .as_deref()
                                    .unwrap_or("no frame returned")
                            );
                            return Ok::<_, anyhow::Error>(());
                        }
                    }
                    tokio::time::sleep(StdDuration::from_millis(10)).await;
                }
            })
            .await
            .context("Timed out waiting for camera snapshot")??;
            view = router(detail.clone(), user, config.clone()).await?;
        }
        let prepared = view.image.as_ref().unwrap().clone();
        assert_eq!(image::guess_format(&prepared)?, image::ImageFormat::Jpeg);
        let image = image::load_from_memory(&prepared)?.into_rgb8();
        assert_eq!((image.width(), image.height()), (2048, 103));
        assert!(image.get_pixel(1024, 51)[1] > 170);
        assert!(image.get_pixel(1024, 0).0.iter().all(|&value| value < 16));
        crate::core::cameras::validate_telegram_photo(prepared.clone()).await?;

        let background = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if let Some((id, bytes)) =
                    crate::core::ui_background::resolve(config.clone(), user).await
                {
                    assert_eq!(id, camera);
                    break bytes;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await?;
        assert_eq!(background, prepared);
        tokio::time::timeout(std::time::Duration::from_secs(3), source).await???;

        let reply = serde_json::json!({"ok": true, "result": {
            "message_id": 88, "date": 1_700_000_000,
            "chat": {"id": user, "type": "private"}
        }});
        let (bot, server) =
            crate::bot::router::control_tests::mock_telegram_edits(vec![(200, reply); 4]).await?;
        send_new_view(&bot, chat, user, view, config.clone()).await?;
        let view = router(detail, user, config.clone()).await?;
        update_view(&bot, chat, MessageId(88), user, view, config.clone()).await?;
        let home = router(Payload::Home, user, config.clone()).await?;
        send_new_view(&bot, chat, user, home, config.clone()).await?;
        let home = router(Payload::Home, user, config.clone()).await?;
        update_view(&bot, chat, MessageId(88), user, home, config).await?;

        let requests = tokio::time::timeout(std::time::Duration::from_secs(3), server).await???;
        let frame = String::from_utf8_lossy(&prepared);
        for (request, method) in requests.iter().zip([
            "sendphoto",
            "editmessagemedia",
            "sendphoto",
            "editmessagemedia",
        ]) {
            assert!(request["method"]
                .as_str()
                .unwrap()
                .to_ascii_lowercase()
                .contains(method));
            assert!(
                request["multipart"]
                    .as_str()
                    .unwrap()
                    .contains(frame.as_ref()),
                "{method} must upload the prepared frame"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn live_refresh_updates_the_visible_classic_home_text_page() -> Result<()> {
        let config = crate::test_support::config().await;
        db::add_user(42, &config.db).await?;
        let mut old = View {
            payload: Payload::Home,
            text: "Старая строка состояния\n".repeat(300),
            ..Default::default()
        };
        crate::bot::text_pages::prepare_classic(&mut old, 42, &config).await?;
        assert!(old.text_page.is_some_and(|page| page.from_home));
        let context = old.payload.to_string();
        crate::core::update_user_state_with_mode(&config, 42, 1, &context, UiMessageMode::Text)
            .await;
        let (bot, server) = crate::bot::router::control_tests::mock_telegram_edits(vec![(
            200,
            serde_json::json!({"ok":true,"result":{"message_id":1,"date":1,
                "chat":{"id":42,"type":"private"},"text":"ok"}}),
        )])
        .await?;
        refresh_current_view(&bot, &config, 42, ChatId(42), MessageId(1), &context).await?;
        let requests = tokio::time::timeout(std::time::Duration::from_secs(3), server).await???;
        assert!(requests[0]["method"]
            .as_str()
            .unwrap()
            .contains("EditMessageText"));
        let text = requests[0]["text"].as_str().unwrap();
        assert!(text.contains("Мой дом"));
        assert!(!text.contains("Старая строка"));
        assert_eq!(config.sessions.get(&42).unwrap().current_context, context);
        Ok(())
    }

    #[tokio::test]
    async fn camera_background_keeps_its_source_until_delivery() -> Result<()> {
        let config = crate::test_support::config().await;
        db::add_user(42, &config.db).await?;
        db::rooms::sync_rooms_from_ha("test", "Test", &config.db).await?;
        sqlx::query("INSERT INTO cameras(id,key,name,room_id,stream_url) VALUES(1,'test','Test',1,'rtsp://unused.invalid')").execute(&config.db).await?;
        db::settings::set_i64(db::settings::UI_BACKGROUND_CAMERA_ID, 1, &config.db).await?;
        config.ui_background_cache.lock().await.cache = Some(crate::models::UiBackgroundCache {
            camera_id: 1,
            bytes: Some(vec![1, 2, 3]),
            captured_at: Some(Utc::now()),
            failed_at: None,
            last_warned_at: None,
            last_error: None,
        });
        let mut view = View::default();
        assert_eq!(
            resolve_view_image(&mut view, 42, &config).await,
            vec![1, 2, 3]
        );
        assert_eq!(
            view.displayed_resources,
            vec![crate::core::types::DisplaySource::Camera { id: 1 }]
        );
        assert!(view_admission(&view, &config, 42, ChatId(42))
            .await?
            .is_some());
        db::access::set_room_access(42, 1, false, false, &config.db).await?;
        assert!(view_admission(&view, &config, 42, ChatId(42))
            .await?
            .is_none());
        Ok(())
    }

    #[tokio::test]
    async fn manual_video_shares_upload_limit_and_reports_failed_compression() -> Result<()> {
        let config = crate::test_support::config().await;
        db::add_user(42, &config.db).await?;
        db::rooms::sync_rooms_from_ha("test", "Test", &config.db).await?;
        sqlx::query("INSERT INTO cameras(id,key,name,room_id,stream_url) VALUES(1,'test','Test',1,'rtsp://unused.invalid')").execute(&config.db).await?;
        let access = CameraDeliveryAccess::new(ChatId(42), 42, 1, &config).await?;
        let message = serde_json::json!({"ok":true,"result":{"message_id":7,"date":1_700_000_000,"chat":{"id":42,"type":"private"},"text":"ok"}});
        let (bot, server) = crate::bot::router::control_tests::mock_telegram_edits(vec![
            (200, message.clone()),
            (200, message),
        ])
        .await?;
        let small = crate::core::cameras::TemporaryMedia::from_bytes_for_test(&[1; 1024]).await?;
        assert!(send_manual_camera_video(&bot, ChatId(42), small, "Manual", 10, &access).await?);
        // Invalid oversized input must enter compression and produce a readable
        // error instead of sending a video that Telegram would reject.
        let oversized = crate::core::cameras::TemporaryMedia::new()?;
        tokio::fs::File::create(oversized.path())
            .await?
            .set_len(TELEGRAM_STANDARD_UPLOAD_LIMIT_BYTES + 1)
            .await?;
        assert!(
            !send_manual_camera_video(&bot, ChatId(42), oversized, "Manual 120s", 120, &access)
                .await?
        );
        let requests = tokio::time::timeout(StdDuration::from_secs(5), server).await???;
        assert!(requests[0]["method"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("sendvideo"));
        assert!(requests[1]["method"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("sendmessage"));
        assert!(requests[1]["text"].as_str().unwrap().contains("Не удалось"));
        Ok(())
    }

    #[tokio::test]
    async fn delayed_camera_delivery_rejects_revoked_readded_user_and_changed_acl() -> Result<()> {
        let config = crate::test_support::config().await;
        db::add_user(42, &config.db).await?;
        db::rooms::sync_rooms_from_ha("test", "Test", &config.db).await?;
        let room: i64 = sqlx::query_scalar("SELECT id FROM rooms WHERE area='test'")
            .fetch_one(&config.db)
            .await?;
        sqlx::query("INSERT INTO cameras(id,key,name,room_id,stream_url) VALUES(1,'test','Test',?,'rtsp://unused.invalid')")
            .bind(room).execute(&config.db).await?;
        let old = CameraDeliveryAccess::new(ChatId(42), 42, 1, &config).await?;
        db::delete_user(42, &config.db).await?;
        db::add_user(42, &config.db).await?;
        assert!(old.check().await.is_err());
        let current = CameraDeliveryAccess::new(ChatId(42), 42, 1, &config).await?;
        db::access::set_room_access(42, room, false, false, &config.db).await?;
        assert!(current.check().await.is_err());
        assert!(CameraDeliveryAccess::new(ChatId(-42), 42, 1, &config)
            .await
            .is_err());
        Ok(())
    }
    use crate::bot::text_commands;

    #[test]
    fn missing_message_errors_are_classified_as_ghost_sessions() {
        assert!(is_missing_message_error(&RequestError::Api(
            teloxide::ApiError::MessageToEditNotFound,
        )));
        assert!(is_missing_message_error(&RequestError::Api(
            teloxide::ApiError::MessageIdInvalid,
        )));
        assert!(!is_missing_message_error(&RequestError::Api(
            teloxide::ApiError::MessageNotModified,
        )));
    }

    #[test]
    fn camera_input_accepts_multiline_format() {
        let input = parse_camera_input(
            "Вход\nrtsp://user:pass@192.168.1.50:554/stream1\n15\nhttps://ha.local/snapshot.jpg",
            10,
        )
        .expect("camera input should parse");

        assert_eq!(input.name, "Вход");
        assert_eq!(
            input.stream_url,
            "rtsp://user:pass@192.168.1.50:554/stream1"
        );
        assert_eq!(input.clip_seconds, 15);
        assert_eq!(
            input.snapshot_url.as_deref(),
            Some("https://ha.local/snapshot.jpg")
        );
    }

    #[test]
    fn camera_input_uses_default_clip_seconds() {
        let input = parse_camera_input("Гараж; rtsp://192.168.1.51/live", 10)
            .expect("camera input should parse");

        assert_eq!(input.name, "Гараж");
        assert_eq!(input.clip_seconds, 10);
        assert!(input.snapshot_url.is_none());
    }

    #[test]
    fn camera_input_rejects_invalid_interval() {
        let error = parse_camera_input("Гараж\nrtsp://192.168.1.51/live\n300", 10)
            .expect_err("invalid interval should fail");

        assert!(error.contains("от 1 до 120"));
    }

    #[test]
    fn video_text_command_requires_seconds_suffix_for_duration() {
        assert_eq!(
            text_commands::split_camera_video_command("камера 3"),
            ("камера 3", None)
        );
        assert_eq!(
            text_commands::split_camera_video_command("камера 3 10с"),
            ("камера 3", Some(10))
        );
        assert_eq!(
            text_commands::split_camera_video_command("#3 15sec"),
            ("#3", Some(15))
        );
    }

    #[test]
    fn device_text_match_allows_words_in_different_order() {
        let haystack = text_commands::normalize_command_text("Коридор Свет light.corridor");

        assert!(text_commands::device_text_matches(
            "свет коридор",
            &haystack
        ));
        assert!(text_commands::device_text_matches(
            "коридор свет",
            &haystack
        ));
        assert!(!text_commands::device_text_matches("свет кухня", &haystack));
    }

    #[test]
    fn device_text_command_accepts_natural_prefix_form() {
        let normalized = text_commands::normalize_command_text("Включи свет в коридоре");
        let (query, action) = text_commands::parse_device_text_command(&normalized)
            .expect("natural command should parse");

        assert_eq!(query, "свет в коридоре");
        assert!(matches!(action, crate::core::devices::DeviceAction::TurnOn));
    }

    #[test]
    fn device_text_match_allows_simple_russian_location_suffixes() {
        let haystack = text_commands::normalize_command_text("Коридор Свет light.corridor");

        assert!(text_commands::device_text_matches(
            "свет в коридоре",
            &haystack
        ));
    }

    #[test]
    fn device_text_match_tolerates_small_stt_mistakes() {
        let haystack = text_commands::normalize_command_text("Коридор Свет light.corridor");

        assert!(text_commands::device_text_matches(
            "свет каридор",
            &haystack
        ));
        assert!(text_commands::device_text_matches(
            "света коридор",
            &haystack
        ));
        assert!(!text_commands::device_text_matches(
            "свет спальня",
            &haystack
        ));
    }

    #[test]
    fn text_command_detector_accepts_supported_commands() {
        assert!(looks_like_text_command("свет коридор вкл"));
        assert!(looks_like_text_command("включи свет в коридоре"));
        assert!(looks_like_text_command("снимок вход"));
        assert!(!looks_like_text_command("привет"));
    }

    #[test]
    fn recording_draft_text_roundtrip_preserves_fields_absent_from_legacy_format() {
        use crate::bot::recording_rule_wizard::{
            build_advanced_rule_text_with_logic, build_source_conditions, RecordingRuleWizard,
            WizardTriggerMode,
        };
        use crate::db::camera_recording_rules::{ConditionLogic, RecordingRuleActiveTime};
        let mut wizard = RecordingRuleWizard::new(1);
        wizard.name = Some("Door".into());
        wizard.camera_id = Some(3);
        wizard.source_device_id = Some(4);
        wizard.source_mode = Some(WizardTriggerMode::AnyChange);
        wizard.cooldown_s = Some(30);
        wizard.active_time = RecordingRuleActiveTime::window(1320, 420, 31).unwrap();
        wizard.group_ids = vec![2, 9];
        wizard.pre_roll_enabled = Some(true);
        wizard.pre_roll_seconds = 23;
        let conditions = build_source_conditions(
            "binary_sensor.door",
            WizardTriggerMode::AnyChange,
            None,
            false,
        )
        .unwrap();
        let text = build_advanced_rule_text_with_logic(
            "Door",
            3,
            ConditionLogic::Any,
            &conditions,
            120,
            240,
            30,
            90,
        );
        let input = parse_recording_rule_input(&text, 300, 300).unwrap();
        apply_recording_rule_input_to_wizard(&mut wizard, input, conditions);
        assert_eq!(
            wizard.active_time,
            RecordingRuleActiveTime::window(1320, 420, 31).unwrap()
        );
        assert_eq!(wizard.group_ids, vec![2, 9]);
        assert_eq!(wizard.pre_roll_enabled, Some(true));
        assert_eq!(wizard.pre_roll_seconds, 23);
        assert!(!wizard.name_touched);
        assert!(!wizard.cooldown_touched);
        assert_eq!(wizard.custom_conditions.as_ref().unwrap().len(), 1);
        assert_eq!(wizard.tail_seconds, Some(120));
        assert_eq!(wizard.max_segment_seconds, Some(240));
        assert!(parse_recording_rule_input(
            "Bad\n3\nany\nsensor.a;bogus;;;4\n60\n240\n10\n30",
            300,
            300
        )
        .unwrap_err()
        .contains("Строка 4"));
    }

    #[test]
    fn recording_rule_input_extracts_copy_block_from_detail_text() {
        let input = parse_recording_rule_input(
            "1. switch.vykliuchatel_0;changed_from_to;off;on;\n2. switch.vykliuchatel_0;changed_from_to;on;off;\n\nТекст правила для копирования и изменения:\nТест: свет в коридоре\n3\nany\nswitch.vykliuchatel_0;changed_from_to;off;on;\nswitch.vykliuchatel_0;changed_from_to;on;off;\n60\n30\n0\n15\n\nЧтобы изменить правило: нажмите ✏️ Изменить.",
            300,
            300,
        )
        .expect("copy block should parse");

        assert_eq!(input.name, "Тест: свет в коридоре");
        assert_eq!(input.camera_id, 3);
        assert_eq!(input.conditions.len(), 2);
        assert_eq!(input.retention_days, 15);
    }

    #[test]
    fn recording_rule_input_extracts_wizard_advanced_block() {
        let input = parse_recording_rule_input(
            "Скопируйте блок ниже, измените если нужно и отправьте сообщением:\n\nЗамок Дверь: открытие или закрытие\n3\nany\nbinary_sensor.zamok_contact;changed_from_to;off;on;\nbinary_sensor.zamok_contact;changed_from_to;on;off;\n60\n300\n0\n30\n\n────────────────────\nОбновлено: 12:00:00",
            300,
            300,
        )
        .expect("wizard advanced block should parse");

        assert_eq!(input.name, "Замок Дверь: открытие или закрытие");
        assert_eq!(input.camera_id, 3);
        assert_eq!(input.conditions.len(), 2);
        assert_eq!(input.retention_days, 30);
    }

    #[test]
    fn empty_view_image_falls_back_to_placeholder() {
        let image = non_empty_image_or_placeholder(Some(&[]), "test image");

        assert_eq!(image, crate::bot::utils::UI_PLACEHOLDER_BYTES);
    }

    #[test]
    fn long_view_text_uses_text_message_mode() {
        let text = "x".repeat(TELEGRAM_PHOTO_CAPTION_LIMIT_CHARS + 1);

        assert!(should_send_view_as_text(&text));
    }

    #[test]
    fn compact_menus_keep_background_and_images_with_text_fallback_for_long_captions() {
        let mut view = View {
            compact: true,
            text: "Кухня".into(),
            ..Default::default()
        };
        assert_eq!(view_mode(&view.get_text()), UiMessageMode::Photo);
        view.image = Some(vec![1, 2, 3]);
        assert_eq!(view_mode(&view.get_text()), UiMessageMode::Photo);
        view.compact = false;
        assert_eq!(view_mode(&view.get_text()), UiMessageMode::Photo);
        view.text = "x".repeat(TELEGRAM_PHOTO_CAPTION_LIMIT_CHARS + 1);
        assert_eq!(view_mode(&view.get_text()), UiMessageMode::Text);
    }

    #[test]
    fn file_size_is_formatted_in_decimal_mb() {
        assert_eq!(crate::bot::format::decimal_mb(58_858_228), "58.9 MB");
    }

    #[test]
    fn tiny_cached_compressed_video_is_treated_as_stale() {
        assert!(!is_usable_telegram_compressed_video(136_508));
        assert!(is_usable_telegram_compressed_video(5_000_000));
        assert!(!is_usable_telegram_compressed_video(51_000_000));
    }
}

#[cfg(test)]
#[path = "voice_delivery_tests.rs"]
mod voice_delivery_tests;

#[cfg(test)]
#[path = "command_delivery_tests.rs"]
mod command_delivery_tests;
