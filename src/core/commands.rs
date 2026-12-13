use crate::core::action_results::{ActionResult, Outcome, TargetKind, TargetResult};
pub use crate::core::devices::DeviceTargetSnapshot as LightCommandTarget;
use crate::core::devices::{
    CriticalConsent, CriticalConsentRequired, DeviceAction, DeviceDispatchAuthorization,
    DeviceTargetChanged, InteractionResult, VoiceAccessRevoked,
};
use crate::db;
use crate::db::pending_commands::PendingCommandSource;
use crate::models::AppConfig;
use crate::options::VoiceCommandEngine;
use anyhow::{Context, Result};
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

mod review;
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
pub(crate) struct VoiceCancelled;

impl VoiceCancelled {
    pub(crate) const REASON: &str = "Cancelled before sending / Отменено до отправки";
}

impl std::fmt::Display for VoiceCancelled {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(Self::REASON)
    }
}

impl std::error::Error for VoiceCancelled {}

pub(crate) struct VoiceDispatch<'a> {
    token: &'a CancellationToken,
    attempted: AtomicBool,
}

impl<'a> VoiceDispatch<'a> {
    pub(crate) fn new(token: &'a CancellationToken) -> Self {
        Self {
            token,
            attempted: AtomicBool::new(false),
        }
    }

    pub(crate) fn check(&self) -> Result<()> {
        anyhow::ensure!(!self.token.is_cancelled(), VoiceCancelled);
        Ok(())
    }

    pub(crate) fn begin_attempt(&self) -> Result<()> {
        // The successful cancellation check accepts this one HA request.
        // Callers immediately poll it and wait for its outcome.
        self.check()?;
        self.attempted.store(true, Ordering::Relaxed);
        Ok(())
    }

    pub(crate) fn attempted(&self) -> bool {
        self.attempted.load(Ordering::Relaxed)
    }
}

fn check_voice_cancellation(dispatch: Option<&VoiceDispatch<'_>>) -> Result<()> {
    dispatch.map_or(Ok(()), VoiceDispatch::check)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommandSource {
    Text,
    Voice,
}

impl CommandSource {
    fn pending_source(self) -> PendingCommandSource {
        match self {
            Self::Text => PendingCommandSource::Text,
            Self::Voice => PendingCommandSource::Voice,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CommandIntent {
    DeviceAction {
        device_id: i64,
        action: SerializableDeviceAction,
    },
    AllLightsAction {
        action: SerializableDeviceAction,
    },
    ScopedLightsAction {
        room_id: Option<i64>,
        scope_label: String,
        targets: Vec<LightCommandTarget>,
        action: SerializableDeviceAction,
    },
    MultiDeviceAction {
        device_ids: Vec<i64>,
        action: SerializableDeviceAction,
    },
    CameraSnapshot {
        camera_id: i64,
    },
    CameraClip {
        camera_id: i64,
        seconds: u32,
    },
    CameraArchive {
        camera_id: i64,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SerializableDeviceAction {
    Toggle,
    TurnOn,
    TurnOff,
}

impl SerializableDeviceAction {
    fn to_device_action(self) -> DeviceAction {
        match self {
            Self::Toggle => DeviceAction::Toggle,
            Self::TurnOn => DeviceAction::TurnOn,
            Self::TurnOff => DeviceAction::TurnOff,
        }
    }
}

impl TryFrom<DeviceAction> for SerializableDeviceAction {
    type Error = anyhow::Error;

    fn try_from(value: DeviceAction) -> Result<Self> {
        match value {
            DeviceAction::Toggle => Ok(Self::Toggle),
            DeviceAction::TurnOn => Ok(Self::TurnOn),
            DeviceAction::TurnOff => Ok(Self::TurnOff),
            _ => anyhow::bail!("это действие пока не поддерживается текстовой командой"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ParsedCommand {
    pub intent: CommandIntent,
}

#[derive(Debug, Clone)]
pub enum CommandExecution {
    Done {
        message: String,
        displayed_resources: Vec<crate::core::types::DisplaySource>,
        admission_generation: String,
    },
    NeedsConfirmation {
        pending_id: i64,
    },
    OpenCameraArchive {
        camera_id: i64,
    },
    SendCameraSnapshot {
        camera_id: i64,
    },
    SendCameraClip {
        camera_id: i64,
        seconds: u32,
    },
    NotACommand,
    NeedsChoice {
        choice_id: i64,
    },
    SavedResult {
        pending_id: i64,
    },
}

pub async fn execute_text(
    user_id: u64,
    is_admin: bool,
    source: CommandSource,
    text: &str,
    config: &Arc<AppConfig>,
) -> Result<CommandExecution> {
    execute_text_with_dispatch(user_id, is_admin, source, text, config, None).await
}

async fn execute_text_with_dispatch(
    user_id: u64,
    is_admin: bool,
    source: CommandSource,
    text: &str,
    config: &Arc<AppConfig>,
    dispatch: Option<&VoiceDispatch<'_>>,
) -> Result<CommandExecution> {
    check_voice_cancellation(dispatch)?;
    if source == CommandSource::Voice
        && !db::access::can_use_voice(user_id, is_admin, &config.db).await?
    {
        anyhow::bail!("голосовые команды выключены для пользователя");
    }

    if user_id == config.root_user {
        db::add_user(user_id, &config.db).await?;
    }
    let admission = db::user::admission_generation(user_id, &config.db)
        .await?
        .context("Access revoked / Доступ отозван")?;
    check_voice_cancellation(dispatch)?;
    db::command_choices::cancel_all(user_id, &admission, &config.db).await?;
    let parsed = match parse_text(user_id, is_admin, text, config).await {
        Ok(Some(parsed)) => parsed,
        Ok(None) => return Ok(CommandExecution::NotACommand),
        Err(error) => {
            let engine = if source == CommandSource::Voice {
                db::access::get_user_voice_command_engine(
                    user_id,
                    config.voice_command_engine,
                    &config.db,
                )
                .await?
            } else {
                VoiceCommandEngine::LocalParser
            };
            return handle_parse_error(
                error,
                (user_id, &admission),
                source,
                text,
                engine.as_str(),
                config,
                dispatch,
            )
            .await;
        }
    };
    anyhow::ensure!(
        db::user::admission_is_current(user_id, &admission, &config.db).await?,
        "Access revoked / Доступ отозван"
    );
    execute_intent(user_id, is_admin, source, text, parsed, config, dispatch).await
}

#[cfg(test)]
pub async fn execute_voice_text(
    user_id: u64,
    is_admin: bool,
    text: &str,
    config: &Arc<AppConfig>,
) -> Result<CommandExecution> {
    execute_voice_text_with_dispatch(user_id, is_admin, text, config, None).await
}

pub(crate) async fn execute_voice_text_with_dispatch(
    user_id: u64,
    is_admin: bool,
    text: &str,
    config: &Arc<AppConfig>,
    dispatch: Option<&VoiceDispatch<'_>>,
) -> Result<CommandExecution> {
    check_voice_cancellation(dispatch)?;
    if !db::access::can_use_voice(user_id, is_admin, &config.db).await? {
        anyhow::bail!("голосовые команды выключены для пользователя");
    }

    let engine =
        db::access::get_user_voice_command_engine(user_id, config.voice_command_engine, &config.db)
            .await?;

    if user_id == config.root_user {
        db::add_user(user_id, &config.db).await?;
    }
    let admission = db::user::admission_generation(user_id, &config.db)
        .await?
        .context("Access revoked / Доступ отозван")?;
    check_voice_cancellation(dispatch)?;
    db::command_choices::cancel_all(user_id, &admission, &config.db).await?;
    match engine {
        VoiceCommandEngine::LocalParser => {
            execute_text_with_dispatch(
                user_id,
                is_admin,
                CommandSource::Voice,
                text,
                config,
                dispatch,
            )
            .await
        }
        VoiceCommandEngine::HaConversationReadonly => {
            let parsed = match parse_bot_owned_text(user_id, text, config).await {
                Ok(parsed) => parsed,
                Err(error) => {
                    return handle_parse_error(
                        error,
                        (user_id, &admission),
                        CommandSource::Voice,
                        text,
                        engine.as_str(),
                        config,
                        dispatch,
                    )
                    .await
                }
            };
            if let Some(parsed) = parsed {
                return execute_intent(
                    user_id,
                    is_admin,
                    CommandSource::Voice,
                    text,
                    parsed,
                    config,
                    dispatch,
                )
                .await;
            }

            let language = db::get_user_language(user_id, &config.db)
                .await?
                .unwrap_or(config.default_language);
            let client = crate::ha::intent_recognition::RecognitionClient::new(
                &config.ha_url,
                &config.ha_token,
                config.voice_stt_timeout_s,
            )?;
            let answer = crate::core::readonly::answer_tracked(
                &client,
                user_id,
                is_admin,
                text,
                language,
                &config.db,
                config.voice_stt_timeout_s,
            );
            let answer = if let Some(dispatch) = dispatch {
                tokio::select! {
                    biased;
                    _ = dispatch.token.cancelled() => return Err(VoiceCancelled.into()),
                    result = answer => result?,
                }
            } else {
                answer.await?
            };
            db::activity_log::log(
                db::activity_log::NewActivity {
                    user_id: Some(user_id),
                    kind: "voice_command",
                    entity_type: "ha_readonly",
                    entity_id: None,
                    action: "readonly_query",
                    status: "ok",
                    message: None,
                },
                &config.db,
            )
            .await?;
            Ok(CommandExecution::Done {
                message: answer.message,
                displayed_resources: answer.displayed_resources,
                admission_generation: admission,
            })
        }
        VoiceCommandEngine::HaConversationFull => {
            let parsed = match parse_bot_owned_text(user_id, text, config).await {
                Ok(parsed) => parsed,
                Err(error) => {
                    return handle_parse_error(
                        error,
                        (user_id, &admission),
                        CommandSource::Voice,
                        text,
                        engine.as_str(),
                        config,
                        dispatch,
                    )
                    .await
                }
            };
            if let Some(parsed) = parsed {
                return execute_intent(
                    user_id,
                    is_admin,
                    CommandSource::Voice,
                    text,
                    parsed,
                    config,
                    dispatch,
                )
                .await;
            }

            let language = db::get_user_language(user_id, &config.db)
                .await?
                .unwrap_or(config.default_language);
            if !can_dispatch_conversation(user_id, is_admin, &admission, config).await? {
                return Ok(conversation_not_sent(language, admission));
            }
            match execute_ha_conversation(user_id, text, &admission, language, config, dispatch)
                .await
            {
                Ok(execution) => Ok(execution),
                Err(error) if error.is::<VoiceCancelled>() => Err(error),
                Err(ha_error) if crate::core::action_results::definitely_not_sent(&ha_error) => {
                    check_voice_cancellation(dispatch)?;
                    if !can_dispatch_conversation(user_id, is_admin, &admission, config).await? {
                        return Ok(conversation_not_sent(language, admission));
                    }
                    db::user::with_admission(
                        db::user::Admission {
                            user_id,
                            generation: admission,
                        },
                        execute_text_with_dispatch(
                            user_id,
                            is_admin,
                            CommandSource::Voice,
                            text,
                            config,
                            dispatch,
                        ),
                    )
                    .await
                }
                Err(_) => Ok(CommandExecution::Done {
                    message: unknown_message(user_id, config).await?,
                    displayed_resources: Vec::new(),
                    admission_generation: admission,
                }),
            }
        }
    }
}

#[cfg(test)]
pub async fn confirm_pending(
    user_id: u64,
    is_admin: bool,
    pending_id: i64,
    config: &Arc<AppConfig>,
) -> Result<CommandExecution> {
    confirm_pending_inner(user_id, is_admin, pending_id, None, config, || ())
        .await?
        .context("No result for an unscoped internal confirmation")
}

pub(crate) async fn confirm_reviewed_pending(
    user_id: u64,
    is_admin: bool,
    pending_id: i64,
    scope: [u8; 16],
    config: &Arc<AppConfig>,
    on_claim: impl FnOnce(),
) -> Result<Option<CommandExecution>> {
    confirm_pending_inner(user_id, is_admin, pending_id, Some(scope), config, on_claim).await
}

pub(crate) async fn reviewed_confirmation_is_current(
    user_id: u64,
    pending_id: i64,
    scope: [u8; 16],
    admission: &str,
    config: &AppConfig,
) -> Result<bool> {
    let Some(pending) = db::pending_commands::get_pending(pending_id, user_id, &config.db)
        .await?
        .filter(|pending| pending.is_active())
    else {
        return Ok(false);
    };
    let Ok(intent) = serde_json::from_str::<CommandIntent>(&pending.intent_json) else {
        return Ok(false);
    };
    Ok(load_matching_review(
        &intent,
        user_id,
        user_id == config.root_user,
        pending_id,
        scope,
        admission,
        config,
    )
    .await?
    .is_some())
}

async fn load_matching_review<'a>(
    intent: &'a CommandIntent,
    user_id: u64,
    is_admin: bool,
    pending_id: i64,
    scope: [u8; 16],
    admission: &str,
    config: &AppConfig,
) -> Result<Option<review::CommandReview<'a>>> {
    let Some(review) =
        review::CommandReview::load(intent, user_id, is_admin, admission, &config.db).await?
    else {
        return Ok(None);
    };
    Ok((review.digest(pending_id, admission)? == Some(scope)).then_some(review))
}

async fn confirm_pending_inner(
    user_id: u64,
    is_admin: bool,
    pending_id: i64,
    scope: Option<[u8; 16]>,
    config: &Arc<AppConfig>,
    on_claim: impl FnOnce(),
) -> Result<Option<CommandExecution>> {
    let admission = db::user::admission_generation(user_id, &config.db)
        .await?
        .context("Access revoked / Доступ отозван")?;
    let Some(pending) = db::pending_commands::get_pending(pending_id, user_id, &config.db)
        .await?
        .filter(|pending| pending.is_active())
    else {
        return Ok(Some(CommandExecution::SavedResult { pending_id }));
    };
    let intent = serde_json::from_str::<CommandIntent>(&pending.intent_json);
    let review = if let Some(scope) = scope {
        let Ok(intent) = intent.as_ref() else {
            return Ok(None);
        };
        let Some(review) = load_matching_review(
            intent, user_id, is_admin, pending_id, scope, &admission, config,
        )
        .await?
        else {
            return Ok(None);
        };
        Some(review)
    } else {
        None
    };
    if !db::pending_commands::claim(pending_id, user_id, &config.db).await? {
        return Ok(Some(CommandExecution::SavedResult { pending_id }));
    }
    on_claim();
    let result = match intent.as_ref() {
        Ok(intent) => {
            let consents = if let Some(review) = &review {
                review.critical_consents()
            } else {
                let scopes = serde_json::from_str::<serde_json::Value>(&pending.intent_json)?
                    .get("critical_consents")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!([]));
                serde_json::from_value(scopes)?
            };
            let reviewed_targets = review.as_ref().map(review::CommandReview::dispatch_targets);
            execute_device_intent(
                user_id,
                is_admin,
                intent,
                &admission,
                config,
                DeviceIntentAuthorization {
                    source: pending.source,
                    consents: &consents,
                    voice_dispatch: None,
                    reviewed_targets: reviewed_targets.as_deref(),
                },
            )
            .await
        }
        Err(_) => Err(anyhow::anyhow!("Invalid command intent")),
    };
    let result = result.unwrap_or_else(|_| {
        ActionResult::new(vec![TargetResult::new(
            TargetKind::Device,
            0,
            Outcome::Failed,
            Some("Validation failed / Проверка не пройдена"),
        )])
    });
    let language = db::get_user_language(user_id, &config.db)
        .await?
        .unwrap_or(config.default_language);
    let message = result.display(user_id, language, config).await?;
    db::pending_commands::finish(pending_id, &result, &message, &config.db).await?;
    let correlation = pending_id.to_string();
    let _ = db::activity_log::log(
        db::activity_log::NewActivity {
            user_id: Some(user_id),
            kind: "command_result",
            entity_type: "pending_command",
            entity_id: Some(&correlation),
            action: "finish",
            status: match result.outcome {
                Outcome::Sent => "sent",
                Outcome::Partial => "partial",
                Outcome::Failed => "failed",
                Outcome::Unknown => "unknown",
            },
            message: Some(&result.summary(language)),
        },
        &config.db,
    )
    .await;

    Ok(Some(CommandExecution::SavedResult { pending_id }))
}

#[cfg(test)]
pub async fn pending_result_text(user: u64, id: i64, config: &Arc<AppConfig>) -> Result<String> {
    let pending = db::pending_commands::get_pending(id, user, &config.db).await?;
    let admission = db::user::admission_generation(user, &config.db).await?;
    Ok(pending_result_text_tracked(
        user,
        pending.as_ref(),
        admission.as_deref().unwrap_or_default(),
        config,
        |_| {},
    )
    .await?
    .0)
}

pub(crate) async fn pending_result_text_tracked(
    user: u64,
    pending: Option<&db::pending_commands::PendingCommand>,
    admission: &str,
    config: &Arc<AppConfig>,
    mut track: impl FnMut(crate::core::types::DisplaySource),
) -> Result<(String, Option<[u8; 16]>)> {
    let lang = db::get_user_language(user, &config.db)
        .await?
        .unwrap_or(config.default_language);
    let unavailable = if lang == crate::i18n::Language::En {
        "Command expired or unavailable."
    } else {
        "Команда истекла или недоступна."
    };
    let Some(pending) = pending else {
        return Ok((unavailable.into(), None));
    };
    if let Some(json) = &pending.result_json {
        let text = serde_json::from_str::<ActionResult>(json)?
            .display_tracked(user, lang, config, &mut track)
            .await?;
        return Ok((text, None));
    }
    if pending.status == "confirmed" {
        return Ok((unknown_message(user, config).await?, None));
    }
    if pending.is_active() {
        let intent: CommandIntent = serde_json::from_str(&pending.intent_json)?;
        if let Some(review) = review::CommandReview::load(
            &intent,
            user,
            user == config.root_user,
            admission,
            &config.db,
        )
        .await?
        {
            let scope = review.digest(pending.id, admission)?;
            return Ok((review.describe(lang, track), scope));
        }
    }
    Ok((
        pending.result_text.clone().unwrap_or_else(|| {
            match pending.status.as_str() {
                "cancelled" => {
                    if lang == crate::i18n::Language::En {
                        "Command cancelled."
                    } else {
                        "Команда отменена."
                    }
                }
                _ => unavailable,
            }
            .to_string()
        }),
        None,
    ))
}

async fn unknown_message(user: u64, config: &Arc<AppConfig>) -> Result<String> {
    let lang = db::get_user_language(user, &config.db)
        .await?
        .unwrap_or(config.default_language);
    Ok(unknown_message_for_language(lang))
}

pub(crate) fn unknown_message_for_language(lang: crate::i18n::Language) -> String {
    if lang == crate::i18n::Language::En {
        "The send outcome could not be determined. Check states first; the command will not be retried automatically."
    } else {
        "Результат отправки не удалось определить. Сначала проверьте состояния; автоматического повтора не будет."
    }.into()
}

pub async fn cancel_pending(user_id: u64, pending_id: i64, config: &Arc<AppConfig>) -> Result<()> {
    let pending = db::pending_commands::get_pending(pending_id, user_id, &config.db)
        .await?
        .context("команда не найдена или уже обработана")?;
    db::pending_commands::mark_cancelled(pending.id, &config.db).await
}

async fn parse_text(
    user_id: u64,
    is_admin: bool,
    text: &str,
    config: &Arc<AppConfig>,
) -> Result<Option<ParsedCommand>> {
    let normalized = crate::bot::text_commands::normalize_command_text(text);

    if let Some(query) = normalized
        .strip_prefix("снимок ")
        .or_else(|| normalized.strip_prefix("snapshot "))
    {
        let camera = resolve_camera(user_id, query, ChoiceAction::Snapshot, config).await?;
        return Ok(Some(ParsedCommand {
            intent: CommandIntent::CameraSnapshot {
                camera_id: camera.id,
            },
        }));
    }

    if let Some(rest) = normalized
        .strip_prefix("видео ")
        .or_else(|| normalized.strip_prefix("video "))
    {
        let (query, seconds) = crate::bot::text_commands::split_camera_video_command(rest);
        let camera = resolve_camera(
            user_id,
            query,
            ChoiceAction::Clip {
                seconds: seconds.unwrap_or(config.camera_default_clip_s),
            },
            config,
        )
        .await?;
        let seconds = seconds.unwrap_or(config.camera_default_clip_s);
        return Ok(Some(ParsedCommand {
            intent: CommandIntent::CameraClip {
                camera_id: camera.id,
                seconds,
            },
        }));
    }

    if let Some(query) = normalized
        .strip_prefix("архив ")
        .or_else(|| normalized.strip_prefix("archive "))
    {
        let camera = resolve_camera(user_id, query, ChoiceAction::Archive, config).await?;
        return Ok(Some(ParsedCommand {
            intent: CommandIntent::CameraArchive {
                camera_id: camera.id,
            },
        }));
    }

    if let Some(parsed) = parse_scoped_lights(user_id, is_admin, &normalized, config).await? {
        return Ok(Some(parsed));
    }

    if let Some((query, action)) = crate::bot::text_commands::parse_device_text_command(&normalized)
    {
        if let Some(parsed) =
            parse_multi_device_action(user_id, is_admin, query, &action, config).await?
        {
            return Ok(Some(parsed));
        }

        let device = resolve_device(
            user_id,
            is_admin,
            query,
            SerializableDeviceAction::try_from(action.clone())?,
            config,
        )
        .await?;
        let action = SerializableDeviceAction::try_from(action)?;
        return Ok(Some(ParsedCommand {
            intent: CommandIntent::DeviceAction {
                device_id: device.id,
                action,
            },
        }));
    }

    Ok(None)
}

async fn parse_bot_owned_text(
    user_id: u64,
    text: &str,
    config: &Arc<AppConfig>,
) -> Result<Option<ParsedCommand>> {
    let normalized = crate::bot::text_commands::normalize_command_text(text);

    if let Some(query) = normalized
        .strip_prefix("снимок ")
        .or_else(|| normalized.strip_prefix("snapshot "))
    {
        let camera = resolve_camera(user_id, query, ChoiceAction::Snapshot, config).await?;
        return Ok(Some(ParsedCommand {
            intent: CommandIntent::CameraSnapshot {
                camera_id: camera.id,
            },
        }));
    }

    if let Some(rest) = normalized
        .strip_prefix("видео ")
        .or_else(|| normalized.strip_prefix("video "))
    {
        let (query, seconds) = crate::bot::text_commands::split_camera_video_command(rest);
        let camera = resolve_camera(
            user_id,
            query,
            ChoiceAction::Clip {
                seconds: seconds.unwrap_or(config.camera_default_clip_s),
            },
            config,
        )
        .await?;
        return Ok(Some(ParsedCommand {
            intent: CommandIntent::CameraClip {
                camera_id: camera.id,
                seconds: seconds.unwrap_or(config.camera_default_clip_s),
            },
        }));
    }

    if let Some(query) = normalized
        .strip_prefix("архив ")
        .or_else(|| normalized.strip_prefix("archive "))
    {
        let camera = resolve_camera(user_id, query, ChoiceAction::Archive, config).await?;
        return Ok(Some(ParsedCommand {
            intent: CommandIntent::CameraArchive {
                camera_id: camera.id,
            },
        }));
    }

    Ok(None)
}

async fn execute_intent(
    user_id: u64,
    is_admin: bool,
    source: CommandSource,
    command_text: &str,
    parsed: ParsedCommand,
    config: &Arc<AppConfig>,
    dispatch: Option<&VoiceDispatch<'_>>,
) -> Result<CommandExecution> {
    check_voice_cancellation(dispatch)?;
    let was_mass = matches!(
        parsed.intent,
        CommandIntent::ScopedLightsAction { .. } | CommandIntent::AllLightsAction { .. }
    );
    let has_multiple_targets = matches!(
        &parsed.intent,
        CommandIntent::MultiDeviceAction { device_ids, .. }
            if device_ids.first().is_some_and(|first| device_ids.iter().any(|id| id != first))
    );
    let consents = capture_critical_consents(&parsed.intent, config).await?;
    if was_mass || has_multiple_targets || !consents.is_empty() {
        let reason = "критичное действие".to_string();
        let expires_at = Utc::now() + Duration::seconds(config.voice_pending_ttl_s as i64);
        let mut intent_json = serde_json::to_value(&parsed.intent)?;
        intent_json
            .as_object_mut()
            .context("Invalid command intent")?
            .insert("critical_consents".into(), serde_json::to_value(&consents)?);
        let intent_json = serde_json::to_string(&intent_json)?;
        check_voice_cancellation(dispatch)?;
        let pending_id = db::pending_commands::create(
            user_id,
            source.pending_source(),
            command_text,
            &intent_json,
            Some(&reason),
            expires_at,
            &config.db,
        )
        .await?;
        if dispatch.is_some_and(|dispatch| dispatch.token.is_cancelled()) {
            db::pending_commands::mark_cancelled(pending_id, &config.db).await?;
            return Err(VoiceCancelled.into());
        }

        return Ok(CommandExecution::NeedsConfirmation { pending_id });
    }

    execute_intent_without_confirmation(user_id, is_admin, source, parsed, config, dispatch).await
}

async fn execute_intent_without_confirmation(
    user_id: u64,
    is_admin: bool,
    source: CommandSource,
    parsed: ParsedCommand,
    config: &Arc<AppConfig>,
    dispatch: Option<&VoiceDispatch<'_>>,
) -> Result<CommandExecution> {
    check_voice_cancellation(dispatch)?;
    match parsed.intent {
        intent @ (CommandIntent::AllLightsAction { .. }
        | CommandIntent::MultiDeviceAction { .. }
        | CommandIntent::ScopedLightsAction { .. }
        | CommandIntent::DeviceAction { .. }) => {
            let admission = db::user::admission_generation(user_id, &config.db)
                .await?
                .context("Access revoked / Доступ отозван")?;
            let result = execute_device_intent(
                user_id,
                is_admin,
                &intent,
                &admission,
                config,
                DeviceIntentAuthorization {
                    source: source.pending_source(),
                    consents: &[],
                    voice_dispatch: dispatch,
                    reviewed_targets: None,
                },
            )
            .await?;
            let lang = db::get_user_language(user_id, &config.db)
                .await?
                .unwrap_or(config.default_language);
            let mut displayed_resources = Vec::new();
            let message = result
                .display_tracked(user_id, lang, config, |source| {
                    displayed_resources.push(source)
                })
                .await?;
            Ok(CommandExecution::Done {
                message,
                displayed_resources,
                admission_generation: admission,
            })
        }
        CommandIntent::CameraSnapshot { camera_id } => {
            ensure_camera_access(user_id, is_admin, camera_id, config).await?;
            Ok(CommandExecution::SendCameraSnapshot { camera_id })
        }
        CommandIntent::CameraClip { camera_id, seconds } => {
            ensure_camera_access(user_id, is_admin, camera_id, config).await?;
            Ok(CommandExecution::SendCameraClip { camera_id, seconds })
        }
        CommandIntent::CameraArchive { camera_id } => {
            ensure_camera_access(user_id, is_admin, camera_id, config).await?;
            Ok(CommandExecution::OpenCameraArchive { camera_id })
        }
    }
}

async fn capture_critical_consents(
    intent: &CommandIntent,
    config: &Arc<AppConfig>,
) -> Result<Vec<CriticalConsent>> {
    let (ids, action) = match intent {
        CommandIntent::DeviceAction { device_id, action } => (vec![*device_id], *action),
        CommandIntent::MultiDeviceAction { device_ids, action } => (device_ids.clone(), *action),
        CommandIntent::ScopedLightsAction {
            targets, action, ..
        } => (
            targets.iter().map(|target| target.device_id).collect(),
            *action,
        ),
        _ => return Ok(Vec::new()),
    };
    let mut consents = Vec::new();
    for (id, entity_id, critical) in critical_target_snapshot(&ids, &config.db).await? {
        let entity_id = entity_id.context("Device missing")?;
        if critical {
            consents.push(CriticalConsent::new(
                id,
                entity_id,
                action.to_device_action(),
            ));
        }
    }
    Ok(consents)
}

async fn critical_target_snapshot(
    ids: &[i64],
    pool: &sqlx::SqlitePool,
) -> Result<Vec<(i64, Option<String>, bool)>> {
    Ok(sqlx::query_as(
        "SELECT requested.value, device.entity_id, COALESCE(device.critical, 0)
         FROM json_each(?) requested LEFT JOIN devices device ON device.id = requested.value
         ORDER BY requested.key",
    )
    .bind(serde_json::to_string(ids)?)
    .fetch_all(pool)
    .await?)
}

async fn ensure_camera_access(
    user_id: u64,
    is_admin: bool,
    camera_id: i64,
    config: &Arc<AppConfig>,
) -> Result<()> {
    if db::cameras::get_accessible_camera(user_id, is_admin, camera_id, &config.db)
        .await?
        .is_some()
    {
        Ok(())
    } else {
        anyhow::bail!("недостаточно прав для просмотра камеры")
    }
}

fn lights_action_body(text: &str) -> Option<(&str, SerializableDeviceAction)> {
    let text = text
        .trim()
        .trim_end_matches(['.', '!', '?', ',', '…'])
        .trim();
    [
        ("включи ", SerializableDeviceAction::TurnOn),
        ("включить ", SerializableDeviceAction::TurnOn),
        ("вкл ", SerializableDeviceAction::TurnOn),
        ("выключи ", SerializableDeviceAction::TurnOff),
        ("выключить ", SerializableDeviceAction::TurnOff),
        ("выкл ", SerializableDeviceAction::TurnOff),
        ("turn on ", SerializableDeviceAction::TurnOn),
        ("turn off ", SerializableDeviceAction::TurnOff),
    ]
    .into_iter()
    .find_map(|(prefix, action)| text.strip_prefix(prefix).map(|rest| (rest.trim(), action)))
}

/// Global scope is an allow-list of complete phrases, never a keyword heuristic.
fn parse_all_lights_action(text: &str) -> Option<SerializableDeviceAction> {
    let (rest, action) = lights_action_body(text)?;
    let phrase = command_tokens(rest).join(" ");
    matches!(
        phrase.as_str(),
        "весь свет"
            | "все света"
            | "свет везде"
            | "везде свет"
            | "свет во всех комнатах"
            | "весь свет во всех комнатах"
            | "свет во всем доме"
            | "весь свет во всем доме"
            | "all lights"
            | "all light"
            | "lights everywhere"
            | "light everywhere"
            | "everywhere lights"
            | "everywhere light"
            | "lights in all rooms"
            | "all lights in all rooms"
            | "all lights in the house"
            | "all lights in the whole house"
    )
    .then_some(action)
}

async fn parse_scoped_lights(
    user: u64,
    admin: bool,
    text: &str,
    config: &Arc<AppConfig>,
) -> Result<Option<ParsedCommand>> {
    let Some((body, action)) = lights_action_body(text) else {
        return Ok(None);
    };
    let global = parse_all_lights_action(text).is_some();
    let words = body.split_whitespace().collect::<Vec<_>>();
    // A light-related word in a device name does not establish a bulk scope.
    // Only a complete quantified noun phrase or an immediately following
    // location preposition enters this parser. "Свет стола" / "Lights kitchen"
    // and named devices qualified by their room stay with the device resolver.
    let (quantified, scope) = if global {
        (true, &[][..])
    } else {
        let (quantified, remainder) = match words.as_slice() {
            ["весь", "свет", rest @ ..]
            | ["все", "света", rest @ ..]
            | ["all", "light" | "lights", rest @ ..] => (true, rest),
            ["свет" | "света", "в" | "во" | "на", rest @ ..]
            | ["light" | "lights", "in", rest @ ..] => (false, rest),
            ["свет" | "света" | "light" | "lights", "кроме" | "except" | "excluding", ..] =>
            {
                anyhow::bail!("Exclusions need clarification / Уточните область без исключения");
            }
            ["свет" | "света" | "light" | "lights", "везде" | "everywhere", ..]
            | ["везде" | "everywhere", "свет" | "света" | "light" | "lights", ..] => {
                anyhow::bail!(
                    "Whole-home qualifiers need clarification / Уточните область всего дома"
                );
            }
            _ => return Ok(None),
        };
        let remainder = if quantified {
            match remainder {
                ["в" | "во" | "на" | "in", scope @ ..] => scope,
                _ => {
                    anyhow::bail!("Specify one room or whole home / Уточните комнату или весь дом")
                }
            }
        } else {
            remainder
        };
        anyhow::ensure!(
            !remainder.iter().any(|word| matches!(
                *word,
                "кроме" | "except" | "excluding" | "комнатах" | "комнаты" | "комнат" | "rooms"
            )),
            "Scope is ambiguous; clarify one room / Область неоднозначна; уточните одну комнату"
        );
        (quantified, remainder)
    };
    if !global && !quantified {
        // Literal accessible aliases may themselves contain a location phrase.
        // Preserve ordinary matching/choice semantics; explicit "all" and
        // unsupported exclusions never use this escape from bulk validation.
        if load_command_device_candidates(user, admin, config)
            .await?
            .iter()
            .any(|candidate| {
                candidate.device.alias.as_deref().is_some_and(|alias| {
                    crate::bot::text_commands::normalize_command_text(alias)
                        .split_whitespace()
                        .eq(words.iter().copied())
                })
            })
        {
            return Ok(None);
        }
    }
    anyhow::ensure!(
        admin,
        "Bulk lights require root / Массовое управление доступно root"
    );
    let (room_id, scope_label) = if global {
        (None, "Весь дом / Whole home".to_string())
    } else {
        // Strip only positional grammar markers. In particular, "living room"
        // is a complete room name; do not discard arbitrary words from it.
        let scope = scope.strip_prefix(&["the"]).unwrap_or(scope);
        let scope = if scope.len() > 1 {
            scope
                .strip_prefix(&["room"])
                .or_else(|| scope.strip_prefix(&["комнате"]))
                .unwrap_or(scope)
        } else {
            scope
        };
        let location = command_tokens(&scope.join(" "));
        anyhow::ensure!(
            !location.is_empty(),
            "Specify one room or whole home / Уточните комнату или весь дом"
        );
        let rooms: Vec<(i64, String, Option<String>)> =
            sqlx::query_as("SELECT id, area, alias FROM rooms")
                .fetch_all(&config.db)
                .await?;
        let matching = rooms
            .into_iter()
            .filter(|(_, area, alias)| {
                [Some(area.as_str()), alias.as_deref()]
                    .into_iter()
                    .flatten()
                    .any(|name| {
                        let room_tokens = command_tokens(name);
                        room_tokens.len() == location.len()
                            && room_tokens.iter().zip(&location).all(|(name, requested)| {
                                name == requested
                                    || command_token_stem(name) == command_token_stem(requested)
                            })
                    })
            })
            .collect::<Vec<_>>();
        anyhow::ensure!(matching.len() == 1, "Room missing or ambiguous; clarify scope / Комната не найдена или неоднозначна; уточните область");
        let (id, area, alias) = &matching[0];
        (Some(*id), alias.clone().unwrap_or_else(|| area.clone()))
    };
    let mut targets = Vec::new();
    for device in db::devices::list_active_lights(&config.db).await? {
        let Some(current_room) =
            db::devices::get_room_id_by_entity(&device.entity_id, &config.db).await?
        else {
            continue;
        };
        if room_id.is_some_and(|id| id != current_room)
            || !db::access::can_control_device(user, admin, device.id, &config.db).await?
        {
            continue;
        }
        targets.push(LightCommandTarget {
            device_id: device.id,
            entity_id: device.entity_id,
            room_id: current_room,
        });
    }
    anyhow::ensure!(
        !targets.is_empty(),
        "No accessible active lights / Нет доступных активных светильников"
    );
    Ok(Some(ParsedCommand {
        intent: CommandIntent::ScopedLightsAction {
            room_id,
            scope_label,
            targets,
            action,
        },
    }))
}

#[derive(Debug)]
struct DeviceCommandCandidate {
    device: crate::core::types::Device,
    room_area: Option<String>,
    room_alias: Option<String>,
}

async fn parse_multi_device_action(
    user_id: u64,
    is_admin: bool,
    query: &str,
    action: &DeviceAction,
    config: &Arc<AppConfig>,
) -> Result<Option<ParsedCommand>> {
    let Some(parts) = parse_multi_device_query(query) else {
        return Ok(None);
    };

    let action = SerializableDeviceAction::try_from(action.clone())?;
    let candidates = load_command_device_candidates(user_id, is_admin, config).await?;
    if candidates.is_empty() {
        anyhow::bail!("доступные устройства не найдены");
    }

    let room = find_room_in_query(parts.normalized_query, &candidates);
    let room_tokens = room
        .as_ref()
        .map(|room| command_tokens(room))
        .unwrap_or_default();

    let mut device_ids = Vec::new();
    let mut unresolved = Vec::new();
    for raw_name in parts.names {
        let name = clean_multi_device_name(raw_name, &room_tokens);
        if name.is_empty() {
            continue;
        }

        let mut matches = candidates
            .iter()
            .filter(|candidate| {
                room.as_deref()
                    .is_none_or(|room| candidate_matches_room(candidate, room))
            })
            .filter(|candidate| candidate_matches_device_name(candidate, &name))
            .collect::<Vec<_>>();
        matches.dedup_by_key(|candidate| candidate.device.id);

        match matches.len() {
            1 => {
                let candidate = matches[0];
                if !device_ids.contains(&candidate.device.id) {
                    device_ids.push(candidate.device.id);
                }
            }
            0 => {
                let location = room
                    .as_deref()
                    .map(|room| format!(" в комнате `{room}`"))
                    .unwrap_or_default();
                anyhow::bail!("устройство `{}`{} не найдено", name, location);
            }
            _ => {
                unresolved.push(
                    matches
                        .iter()
                        .map(|candidate| candidate.device.id)
                        .collect::<Vec<_>>(),
                );
            }
        }
    }

    if !unresolved.is_empty() {
        let candidates = unresolved.remove(0);
        return Err(ChoiceRequest {
            action: ChoiceAction::Device {
                action,
                resolved: device_ids,
                remaining: unresolved,
            },
            candidates,
        }
        .into());
    }
    if device_ids.len() < 2 {
        return Ok(None);
    }

    Ok(Some(ParsedCommand {
        intent: CommandIntent::MultiDeviceAction { device_ids, action },
    }))
}

struct MultiDeviceQuery<'a> {
    normalized_query: &'a str,
    names: Vec<&'a str>,
}

fn parse_multi_device_query(query: &str) -> Option<MultiDeviceQuery<'_>> {
    let normalized_query = query
        .trim()
        .trim_end_matches(['.', '!', '?', ',', '…'])
        .trim();

    if !normalized_query.contains(" и ") && !normalized_query.contains(',') {
        return None;
    }

    let names = normalized_query
        .split([','])
        .flat_map(|part| part.split(" и "))
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();

    if names.len() < 2 {
        return None;
    }

    Some(MultiDeviceQuery {
        normalized_query,
        names,
    })
}

async fn load_command_device_candidates(
    user_id: u64,
    is_admin: bool,
    config: &Arc<AppConfig>,
) -> Result<Vec<DeviceCommandCandidate>> {
    let rows = sqlx::query(
        r#"
        SELECT d.id, d.entity_id, d.alias, r.area AS room_area, r.alias AS room_alias
        FROM devices d
        LEFT JOIN rooms r ON r.id = d.room_id
        WHERE d.archived = 0
          AND (
              d.entity_id LIKE 'light.%'
              OR d.entity_id LIKE 'switch.%'
          )
        ORDER BY d.alias, d.entity_id
        "#,
    )
    .fetch_all(&config.db)
    .await?;

    let mut candidates = Vec::new();
    for row in rows {
        let device = crate::core::types::Device {
            id: row.get("id"),
            entity_id: row.get("entity_id"),
            alias: row.get("alias"),
        };
        if !db::access::can_control_device(user_id, is_admin, device.id, &config.db).await? {
            continue;
        }

        candidates.push(DeviceCommandCandidate {
            device,
            room_area: row.get("room_area"),
            room_alias: row.get("room_alias"),
        });
    }

    Ok(candidates)
}

fn find_room_in_query(query: &str, candidates: &[DeviceCommandCandidate]) -> Option<String> {
    let mut rooms = Vec::new();
    for candidate in candidates {
        if let Some(room) = candidate
            .room_alias
            .as_deref()
            .or(candidate.room_area.as_deref())
        {
            let room = crate::bot::text_commands::normalize_command_text(room);
            if !room.is_empty() && !rooms.contains(&room) {
                rooms.push(room);
            }
        }
    }

    rooms
        .into_iter()
        .filter(|room| phrase_tokens_match(room, query))
        .max_by_key(|room| room.chars().count())
}

fn candidate_matches_room(candidate: &DeviceCommandCandidate, room: &str) -> bool {
    let haystack = crate::bot::text_commands::normalize_command_text(&format!(
        "{} {}",
        candidate.room_area.as_deref().unwrap_or_default(),
        candidate.room_alias.as_deref().unwrap_or_default()
    ));
    phrase_tokens_match(room, &haystack)
}

fn candidate_matches_device_name(candidate: &DeviceCommandCandidate, name: &str) -> bool {
    let haystack = crate::bot::text_commands::normalize_command_text(&format!(
        "{} {}",
        candidate
            .device
            .alias
            .as_deref()
            .unwrap_or(&candidate.device.entity_id),
        candidate.device.entity_id
    ));
    crate::bot::text_commands::device_text_matches(name, &haystack)
}

fn clean_multi_device_name(name: &str, room_tokens: &[String]) -> String {
    command_tokens(name)
        .into_iter()
        .filter(|token| !matches!(token.as_str(), "в" | "во" | "на"))
        .filter(|token| {
            !room_tokens
                .iter()
                .any(|room_token| command_tokens_match(token, room_token))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn phrase_tokens_match(needle: &str, haystack: &str) -> bool {
    let haystack_tokens = command_tokens(haystack);
    let needle_tokens = command_tokens(needle);
    !needle_tokens.is_empty()
        && needle_tokens.iter().all(|needle| {
            haystack_tokens
                .iter()
                .any(|haystack| command_tokens_match(needle, haystack))
        })
}

fn command_tokens(text: &str) -> Vec<String> {
    text.split(|ch: char| !ch.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(crate::bot::text_commands::normalize_command_text)
        .collect()
}

fn command_tokens_match(left: &str, right: &str) -> bool {
    if left == right {
        return true;
    }

    command_token_stem(left) == command_token_stem(right)
        || strsim::levenshtein(left, right) <= 1
        || strsim::jaro_winkler(left, right) >= 0.9
}

fn command_token_stem(token: &str) -> String {
    for suffix in [
        "ыми", "ими", "ого", "ему", "ыми", "ами", "ями", "ой", "ом", "ей", "ым", "им", "ах", "ях",
        "е", "и", "ы", "у", "ю", "я", "а",
    ] {
        if let Some(stem) = token.strip_suffix(suffix) {
            if stem.chars().count() >= 3 {
                return stem.to_string();
            }
        }
    }
    token.to_string()
}

async fn can_dispatch_conversation(
    user_id: u64,
    is_admin: bool,
    admission: &str,
    config: &AppConfig,
) -> Result<bool> {
    if config
        .runtime_status
        .read()
        .await
        .shutdown_requested_at
        .is_some()
    {
        return Ok(false);
    }
    db::access::can_delegate_voice_conversation(
        user_id,
        is_admin,
        admission,
        config.voice_command_engine,
        &config.db,
    )
    .await
}

fn conversation_not_sent(language: crate::i18n::Language, admission: String) -> CommandExecution {
    CommandExecution::Done {
        message: if language == crate::i18n::Language::En {
            "Command was not sent: the voice settings or access changed, or the application is stopping."
        } else {
            "Команда не отправлена: изменились настройки голоса или доступ, либо приложение останавливается."
        }
        .into(),
        displayed_resources: Vec::new(),
        admission_generation: admission,
    }
}

async fn execute_ha_conversation(
    user_id: u64,
    text: &str,
    admission: &str,
    language: crate::i18n::Language,
    config: &AppConfig,
    dispatch: Option<&VoiceDispatch<'_>>,
) -> Result<CommandExecution> {
    let answer = crate::ha::conversation::process(
        &config.ha_url,
        &config.ha_token,
        text,
        language.code(),
        config.voice_stt_timeout_s,
        || dispatch.map_or(Ok(()), VoiceDispatch::begin_attempt),
    )
    .await?;

    let _ = db::activity_log::log(
        db::activity_log::NewActivity {
            user_id: Some(user_id),
            kind: "voice_command",
            entity_type: "ha_conversation",
            entity_id: None,
            action: "conversation",
            status: "ok",
            message: None,
        },
        &config.db,
    )
    .await;

    Ok(CommandExecution::Done {
        message: format!("HA Assist: {}", answer),
        displayed_resources: Vec::new(),
        admission_generation: admission.to_owned(),
    })
}

#[cfg(test)]
mod voice_engine_tests {
    use super::*;

    #[test]
    fn parses_all_lights_commands_with_stt_punctuation() {
        assert_eq!(
            parse_all_lights_action("включи свет во всех комнатах."),
            Some(SerializableDeviceAction::TurnOn)
        );
        assert_eq!(
            parse_all_lights_action("выключи весь свет"),
            Some(SerializableDeviceAction::TurnOff)
        );
        assert_eq!(
            parse_all_lights_action("turn on all lights"),
            Some(SerializableDeviceAction::TurnOn)
        );
        assert_eq!(parse_all_lights_action("включи свет в коридоре"), None);
    }

    #[test]
    fn parses_multi_device_query_in_both_word_orders() {
        let first = parse_multi_device_query("на кухне люстру и подсветку.").unwrap();
        assert_eq!(first.names, vec!["на кухне люстру", "подсветку"]);

        let second = parse_multi_device_query("люстру и подсветку на кухне").unwrap();
        assert_eq!(second.names, vec!["люстру", "подсветку на кухне"]);

        assert!(parse_multi_device_query("люстру на кухне").is_none());
    }

    #[test]
    fn cleans_room_words_from_multi_device_parts() {
        let room_tokens = command_tokens("кухня");

        assert_eq!(
            clean_multi_device_name("на кухне люстру", &room_tokens),
            "люстру"
        );
        assert_eq!(
            clean_multi_device_name("подсветку на кухне", &room_tokens),
            "подсветку"
        );
    }

    #[test]
    fn matches_inflected_room_tokens() {
        assert!(phrase_tokens_match("кухня", "включи на кухне люстру"));
        assert!(phrase_tokens_match("коридор", "свет в коридоре"));
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ChoiceAction {
    Device {
        action: SerializableDeviceAction,
        resolved: Vec<i64>,
        remaining: Vec<Vec<i64>>,
    },
    Snapshot,
    Clip {
        seconds: u32,
    },
    Archive,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChoiceContext {
    pub action: ChoiceAction,
    pub candidates: Vec<i64>,
    pub text: String,
    pub source: CommandSource,
    pub engine: String,
    pub back: crate::bot::router::Payload,
}

#[derive(Debug)]
struct ChoiceRequest {
    action: ChoiceAction,
    candidates: Vec<i64>,
}
impl std::fmt::Display for ChoiceRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Choose a target / Уточните цель")
    }
}
impl std::error::Error for ChoiceRequest {}

async fn handle_parse_error(
    error: anyhow::Error,
    (user, generation): (u64, &str),
    source: CommandSource,
    text: &str,
    engine: &str,
    config: &Arc<AppConfig>,
    dispatch: Option<&VoiceDispatch<'_>>,
) -> Result<CommandExecution> {
    let request = match error.downcast::<ChoiceRequest>() {
        Ok(request) => request,
        Err(error) => return Err(error),
    };
    let back = config
        .sessions
        .get(&user)
        .and_then(|session| crate::bot::router::Payload::from_string(&session.current_context).ok())
        .map(|p| p.for_refresh())
        .unwrap_or(crate::bot::router::Payload::Home);
    let context = ChoiceContext {
        action: request.action,
        candidates: request.candidates,
        text: text.to_string(),
        source,
        engine: engine.to_string(),
        back,
    };
    check_voice_cancellation(dispatch)?;
    let choice_id = db::command_choices::create_for_admission(
        user,
        generation,
        &serde_json::to_string(&context)?,
        &config.db,
    )
    .await?;
    if dispatch.is_some_and(|dispatch| dispatch.token.is_cancelled()) {
        db::command_choices::cancel(choice_id, user, &config.db).await?;
        return Err(VoiceCancelled.into());
    }
    Ok(CommandExecution::NeedsChoice { choice_id })
}

#[cfg(test)]
#[tokio::test]
async fn delayed_voice_choice_cannot_replace_the_regranted_users_choice() -> Result<()> {
    let mut config = crate::test_support::config().await;
    let (events, _) = tokio::sync::mpsc::channel(8);
    let ha = Arc::new(crate::ha::mock::MockHa::open(config.db.clone(), events).await?);
    ha.seed_inventory().await?;
    Arc::get_mut(&mut config).unwrap().ha_client = ha;
    let user = 42;
    db::add_user(user, &config.db).await?;
    let old = db::user::admission_generation(user, &config.db)
        .await?
        .unwrap();
    let target: i64 =
        sqlx::query_scalar("SELECT id FROM devices WHERE entity_id='light.floor_lamp'")
            .fetch_one(&config.db)
            .await?;
    let other: i64 = sqlx::query_scalar(
        "SELECT id FROM devices WHERE entity_id LIKE 'light.%' AND id!=? ORDER BY id LIMIT 1",
    )
    .bind(target)
    .fetch_one(&config.db)
    .await?;
    sqlx::query("UPDATE devices SET alias='Дубликат' WHERE id IN (?,?)")
        .bind(target)
        .bind(other)
        .execute(&config.db)
        .await?;
    let text = "включи Дубликат";
    let Err(delayed) = parse_text(user, false, text, &config).await else {
        panic!("expected a choice from the original voice request");
    };
    assert!(delayed.is::<ChoiceRequest>());

    db::delete_user(user, &config.db).await?;
    db::add_user(user, &config.db).await?;
    let fresh = db::user::admission_generation(user, &config.db)
        .await?
        .unwrap();
    assert_ne!(old, fresh);
    let CommandExecution::NeedsChoice { choice_id } =
        execute_text(user, false, CommandSource::Text, text, &config).await?
    else {
        panic!("expected a choice for the regranted user");
    };

    let rejected = db::user::with_admission(
        db::user::Admission {
            user_id: user,
            generation: old.clone(),
        },
        handle_parse_error(
            delayed,
            (user, &old),
            CommandSource::Voice,
            text,
            VoiceCommandEngine::LocalParser.as_str(),
            &config,
            None,
        ),
    )
    .await;
    assert!(rejected.is_err());
    db::command_choices::cancel_all(user, &old, &config.db).await?;
    assert!(!db::command_choices::claim(choice_id, user, &old, &config.db).await?);
    let pending: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM command_choices WHERE user_id=? AND status='pending'")
            .bind(user as i64)
            .fetch_all(&config.db)
            .await?;
    assert_eq!(pending, [choice_id]);

    let execution = db::user::with_admission(
        db::user::Admission {
            user_id: user,
            generation: fresh,
        },
        choose_target(user, choice_id, target, &config),
    )
    .await?;
    assert!(matches!(execution, CommandExecution::Done { .. }));
    let states = config
        .ha_client
        .fetch_states_by_ids(&["light.floor_lamp".into()])
        .await?;
    assert_eq!(states[0].state, "on");
    Ok(())
}

async fn resolve_camera(
    user: u64,
    query: &str,
    action: ChoiceAction,
    config: &Arc<AppConfig>,
) -> Result<db::cameras::Camera> {
    let mut cameras = crate::bot::text_commands::camera_candidates(user, query, config).await?;
    match cameras.len() {
        0 => anyhow::bail!("Camera not found / Камера не найдена"),
        1 => Ok(cameras.remove(0)),
        _ => Err(ChoiceRequest {
            action,
            candidates: cameras.iter().map(|camera| camera.id).collect(),
        }
        .into()),
    }
}
async fn resolve_device(
    user: u64,
    admin: bool,
    query: &str,
    action: SerializableDeviceAction,
    config: &Arc<AppConfig>,
) -> Result<crate::core::types::Device> {
    let mut devices =
        crate::bot::text_commands::device_candidates(user, admin, query, config).await?;
    match devices.len() {
        0 => anyhow::bail!("Device not found / Устройство не найдено"),
        1 => Ok(devices.remove(0)),
        _ => Err(ChoiceRequest {
            action: ChoiceAction::Device {
                action,
                resolved: vec![],
                remaining: vec![],
            },
            candidates: devices.iter().map(|device| device.id).collect(),
        }
        .into()),
    }
}

pub async fn choose_target(
    user: u64,
    id: i64,
    target: i64,
    config: &Arc<AppConfig>,
) -> Result<CommandExecution> {
    let generation = db::user::admission_generation(user, &config.db)
        .await?
        .context("Access revoked / Доступ отозван")?;
    let record = db::command_choices::get(id, user, &config.db)
        .await?
        .context("Choice unavailable / Выбор недоступен")?;
    let mut context: ChoiceContext = serde_json::from_str(&record.context_json)?;
    anyhow::ensure!(
        context.candidates.contains(&target),
        "Target unavailable / Цель недоступна"
    );
    anyhow::ensure!(db::command_choices::claim(id, user, &generation, &config.db).await?, "Choice expired or completed. Repeat the command / Выбор истёк или завершён. Повторите команду");
    let admin = user == config.root_user;
    if context.source == CommandSource::Voice {
        anyhow::ensure!(
            db::access::can_use_voice(user, admin, &config.db).await?,
            "Voice access revoked / Голосовой доступ отозван"
        );
    }
    let intent = match &mut context.action {
        ChoiceAction::Device {
            action,
            resolved,
            remaining,
        } => {
            anyhow::ensure!(
                db::access::can_control_device(user, admin, target, &config.db).await?,
                "Access revoked / Доступ отозван"
            );
            if !resolved.contains(&target) {
                resolved.push(target);
            }
            if !remaining.is_empty() {
                context.candidates = remaining.remove(0);
                // A second ambiguous part shares the initial deadline; choosing does not extend it.
                let next = db::command_choices::create_until(
                    user,
                    &generation,
                    &serde_json::to_string(&context)?,
                    record.expires_at,
                    &config.db,
                )
                .await?;
                return Ok(CommandExecution::NeedsChoice { choice_id: next });
            }
            if resolved.len() == 1 {
                CommandIntent::DeviceAction {
                    device_id: target,
                    action: *action,
                }
            } else {
                CommandIntent::MultiDeviceAction {
                    device_ids: resolved.clone(),
                    action: *action,
                }
            }
        }
        ChoiceAction::Snapshot => CommandIntent::CameraSnapshot { camera_id: target },
        ChoiceAction::Clip { seconds } => CommandIntent::CameraClip {
            camera_id: target,
            seconds: *seconds,
        },
        ChoiceAction::Archive => CommandIntent::CameraArchive { camera_id: target },
    };
    match &intent {
        CommandIntent::DeviceAction { device_id, .. } => {
            db::devices::get_device_by_id(*device_id, &config.db)
                .await?
                .context("Device removed")?;
        }
        CommandIntent::MultiDeviceAction { .. } => {}
        _ => {
            ensure_camera_access(user, admin, target, config).await?;
        }
    }
    let correlation = id.to_string();
    let _ = db::activity_log::log(
        db::activity_log::NewActivity {
            user_id: Some(user),
            kind: "command_choice",
            entity_type: "command_choice",
            entity_id: Some(&correlation),
            action: "select",
            status: "ok",
            message: None,
        },
        &config.db,
    )
    .await;
    execute_intent(
        user,
        admin,
        context.source,
        &context.text,
        ParsedCommand { intent },
        config,
        None,
    )
    .await
}

struct DeviceIntentAuthorization<'a> {
    source: PendingCommandSource,
    consents: &'a [CriticalConsent],
    voice_dispatch: Option<&'a VoiceDispatch<'a>>,
    reviewed_targets: Option<&'a [LightCommandTarget]>,
}

async fn execute_device_intent(
    user: u64,
    admin: bool,
    intent: &CommandIntent,
    admission: &str,
    config: &Arc<AppConfig>,
    authorization: DeviceIntentAuthorization<'_>,
) -> Result<ActionResult> {
    let (ids, action) = match intent {
        CommandIntent::DeviceAction { device_id, action } => (vec![*device_id], *action),
        CommandIntent::MultiDeviceAction { device_ids, action } => (device_ids.clone(), *action),
        CommandIntent::AllLightsAction { .. } => {
            anyhow::bail!("Legacy bulk command expired; repeat it to review targets / Повторите команду для проверки целей");
        }
        CommandIntent::ScopedLightsAction {
            targets, action, ..
        } => {
            anyhow::ensure!(
                admin,
                "Bulk lights require root / Массовое управление доступно root"
            );
            (
                targets.iter().map(|target| target.device_id).collect(),
                *action,
            )
        }
        _ => anyhow::bail!("Unsupported confirmed command"),
    };
    let ids = authorization.reviewed_targets.map_or(ids, |targets| {
        targets.iter().map(|target| target.device_id).collect()
    });
    anyhow::ensure!(!ids.is_empty(), "No targets / Нет устройств");
    let mut targets = Vec::new();
    for id in ids {
        if check_voice_cancellation(authorization.voice_dispatch).is_err() {
            targets.push(TargetResult::new(
                TargetKind::Device,
                id,
                Outcome::Failed,
                Some(VoiceCancelled::REASON),
            ));
            continue;
        }
        let result = async {
            anyhow::ensure!(
                config
                    .runtime_status
                    .read()
                    .await
                    .shutdown_requested_at
                    .is_none(),
                "Application is stopping; command was not sent"
            );
            anyhow::ensure!(
                db::user::admission_is_current(user, admission, &config.db).await?,
                "Access revoked / Доступ отозван"
            );
            let expected_target = if let Some(reviewed) = authorization.reviewed_targets {
                Some(reviewed.iter().find(|target| target.device_id == id).context("Missing reviewed target")?)
            } else if let CommandIntent::ScopedLightsAction {
                    targets, room_id, ..
                } = intent
                {
                    let expected = targets
                        .iter()
                        .find(|target| target.device_id == id)
                        .context("Missing target")?;
                    if room_id.is_some_and(|room| room != expected.room_id)
                        || !expected.is_current(&config.db).await?
                    {
                        return Ok(TargetResult::new(
                            TargetKind::Device,
                            id,
                            Outcome::Failed,
                            Some("Target changed / Цель изменилась"),
                        ));
                    }
                    Some(expected)
                } else {
                    None
                };
            if !db::access::can_control_device(user, admin, id, &config.db).await? {
                return Ok(TargetResult::new(
                    TargetKind::Device,
                    id,
                    Outcome::Failed,
                    Some("Access revoked / Доступ отозван"),
                ));
            }
            let Some(_) = db::devices::get_device_by_id(id, &config.db).await? else {
                return Ok(TargetResult::new(
                    TargetKind::Device,
                    id,
                    Outcome::Failed,
                    Some("Device removed / Устройство удалено"),
                ));
            };
            let consent = authorization.consents.iter().find(|scope| scope.targets_device(id));
            match crate::core::devices::handle_device_interaction_with_consent(
                config,
                user,
                admission,
                id,
                action.to_device_action(),
                expected_target,
                DeviceDispatchAuthorization {
                    consent,
                    requires_voice: authorization.source == PendingCommandSource::Voice,
                    voice_dispatch: authorization.voice_dispatch,
                },
            )
            .await
            {
                Ok(InteractionResult::Processed | InteractionResult::ProcessedWithDetail) => Ok(TargetResult::new(
                    TargetKind::Device,
                    id,
                    Outcome::Sent,
                    None,
                )),
                Ok(InteractionResult::Error { .. }) => Ok(TargetResult::new(
                    TargetKind::Device,
                    id,
                    Outcome::Unknown,
                    Some("HA response unavailable / Нет подтверждения HA"),
                )),
                Ok(InteractionResult::Rejected { error }) => Ok(TargetResult::new(
                    TargetKind::Device,
                    id,
                    Outcome::Failed,
                    Some(&error),
                )),
                Ok(_) => Ok(TargetResult::new(
                    TargetKind::Device,
                    id,
                    Outcome::Failed,
                    Some("Unsupported action / Действие недоступно"),
                )),
                // Err is before dispatch: state read or admission/ACL/snapshot validation.
                Err(error) => Ok(TargetResult::new(
                    TargetKind::Device,
                    id,
                    Outcome::Failed,
                    Some(if error.is::<DeviceTargetChanged>() {
                        "Target changed / Цель изменилась"
                    } else if error.is::<CriticalConsentRequired>() {
                        "Critical device requires a new confirmation / Критичное устройство требует нового подтверждения"
                    } else if error.is::<VoiceAccessRevoked>() {
                        VoiceAccessRevoked::REASON
                    } else if error.is::<VoiceCancelled>() {
                        VoiceCancelled::REASON
                    } else {
                        "Device state unavailable / Состояние недоступно"
                    }),
                )),
            }
        }
        .await;
        targets.push(result.unwrap_or_else(|_: anyhow::Error| {
            TargetResult::new(
                TargetKind::Device,
                id,
                Outcome::Failed,
                Some("Validation failed / Проверка не пройдена"),
            )
        }));
    }
    let result = ActionResult::new(targets);
    let summary = result.summary(config.default_language);
    let _ = db::activity_log::log(
        db::activity_log::NewActivity {
            user_id: Some(user),
            kind: "device",
            entity_type: "command",
            entity_id: None,
            action: "command",
            status: match result.outcome {
                Outcome::Sent => "ok",
                Outcome::Partial => "partial",
                _ => "error",
            },
            message: Some(&summary),
        },
        &config.db,
    )
    .await;
    Ok(result)
}
