use crate::i18n::Language;
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Deserializer};
use std::fs;
use std::ops::RangeInclusive;
use std::path::Path;

pub(crate) const VOICE_PCM_SAMPLE_RATE: RangeInclusive<u32> = 8_000..=48_000;
pub(crate) const VOICE_MAX_DURATION_S: u32 = 120;

/// Настройки приложения.
/// Соответствует Google Rust Style Guide: использование документационных комментариев и явная типизация.
#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct AppOptions {
    pub bot_token: String,

    /// Isolated Telegram HTML demo; never initializes HA or the application database.
    #[serde(default)]
    pub widget_demo_enabled: bool,

    /// Enable HTML presentation in the regular bot, independently of the demo.
    #[serde(default)]
    pub html_widgets_enabled: bool,

    /// Run the regular bot against a persistent local HA mock and isolated database.
    #[serde(default)]
    pub ha_mock_enabled: bool,

    /// ID владельца бота. Может прийти как число или как строка в кавычках.
    #[serde(deserialize_with = "flexible_u64")]
    pub root_user: u64,

    /// Auto-delete notification messages after this many seconds; 0 keeps them.
    #[serde(default = "default_delete_notification_messages_timeout_s")]
    pub delete_notification_messages_timeout_s: u64,

    /// Как часто фоновый worker обновляет открытые экраны и служебные данные.
    #[serde(default = "default_background_maintenance_interval_s")]
    pub background_maintenance_interval_s: u64,

    /// Минимальная пауза между live refresh от событий Home Assistant.
    #[serde(default = "default_event_refresh_min_interval_s")]
    pub event_refresh_min_interval_s: u64,

    /// Сколько часов хранить открытую UI-сессию без активности пользователя.
    #[serde(default = "default_session_ttl_hours")]
    pub session_ttl_hours: u64,

    /// Дополнительный запас к Telegram RetryAfter, чтобы не попасть в граничную секунду лимита.
    #[serde(default = "default_telegram_retry_after_extra_delay_s")]
    pub telegram_retry_after_extra_delay_s: u64,

    /// Язык интерфейса по умолчанию для пользователей без персональной настройки.
    #[serde(default)]
    pub default_language: Language,

    /// Доступные длительности коротких видео с камер.
    #[serde(default = "default_camera_clip_intervals_s")]
    pub camera_clip_intervals_s: Vec<u32>,

    /// Длительность ролика по умолчанию для камеры, если она не задана у самой камеры.
    #[serde(default = "default_camera_default_clip_s")]
    pub camera_default_clip_s: u32,

    /// Максимальное продление событийной записи после последнего события.
    #[serde(default = "default_camera_recording_max_tail_seconds")]
    pub camera_recording_max_tail_seconds: u32,

    /// Максимальная длительность одного архивного видеофайла.
    #[serde(default = "default_camera_recording_max_segment_seconds")]
    pub camera_recording_max_segment_seconds: u32,

    /// Максимум событийных записей, которые пишутся одновременно.
    #[serde(default = "default_camera_recording_max_parallel_jobs")]
    pub camera_recording_max_parallel_jobs: usize,

    /// Корневая папка локального архива записей.
    #[serde(default = "default_camera_recording_storage_root")]
    pub camera_recording_storage_root: String,

    #[serde(default)]
    pub voice_enabled: bool,

    #[serde(default)]
    pub voice_stt_provider: VoiceSttProvider,

    #[serde(default)]
    pub voice_command_engine: VoiceCommandEngine,

    #[serde(default)]
    pub voice_ha_pipeline_id: Option<String>,

    #[serde(default = "default_voice_stt_sample_rate")]
    pub voice_stt_sample_rate: u32,

    #[serde(rename = "voice_confirm_dangerous", default = "default_true")]
    _legacy_voice_confirm_dangerous: bool,

    #[serde(default = "default_voice_pending_ttl_s")]
    pub voice_pending_ttl_s: u64,

    #[serde(default = "default_voice_max_audio_size_mb")]
    pub voice_max_audio_size_mb: u64,

    #[serde(default = "default_voice_max_audio_duration_s")]
    pub voice_max_audio_duration_s: u32,

    #[serde(default = "default_voice_stt_timeout_s")]
    pub voice_stt_timeout_s: u64,

    #[serde(default = "default_true")]
    pub voice_show_recognized_text: bool,

    #[serde(default)]
    pub voice_response_format: VoiceResponseFormat,
}

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum VoiceSttProvider {
    #[default]
    HaPipeline,
    ExternalStt,
    LocalStt,
}

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum VoiceCommandEngine {
    #[default]
    LocalParser,
    HaConversationReadonly,
    #[serde(alias = "ha_conversation")]
    HaConversationFull,
}

impl VoiceCommandEngine {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LocalParser => "local_parser",
            Self::HaConversationReadonly => "ha_conversation_readonly",
            Self::HaConversationFull => "ha_conversation_full",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::LocalParser => "локальный",
            Self::HaConversationReadonly => "HA readonly",
            Self::HaConversationFull => "HA full",
        }
    }

    pub fn from_db(value: &str) -> Self {
        match value {
            "ha_conversation" | "ha_conversation_full" => Self::HaConversationFull,
            "ha_conversation_readonly" => Self::HaConversationReadonly,
            _ => Self::LocalParser,
        }
    }

    pub fn next_for_profile(self) -> Self {
        match self {
            Self::LocalParser => Self::HaConversationReadonly,
            Self::HaConversationReadonly => Self::HaConversationFull,
            Self::HaConversationFull => Self::LocalParser,
        }
    }
}

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum VoiceResponseFormat {
    #[default]
    Text,
    Voice,
    Both,
}

impl AppOptions {
    /// Загружает и валидирует файл конфигурации.
    pub fn load<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path = path.as_ref();

        ensure!(path.exists(), "Configuration file not found: {:?}", path);

        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read options file: {:?}", path))?;

        Self::from_json(&content)
    }

    fn from_json(content: &str) -> Result<Self> {
        let mut document: serde_json::Value =
            serde_json::from_str(content).context("Invalid options JSON")?;
        let object = document
            .as_object_mut()
            .context("Options must be a JSON object")?;
        if let Some(extra) = object.remove("extra_options") {
            let extra = extra
                .as_str()
                .context("extra_options must be a JSON string")?;
            if !extra.trim().is_empty() {
                let extra: serde_json::Value =
                    serde_json::from_str(extra).context("Invalid JSON in extra_options")?;
                let extra = extra
                    .as_object()
                    .context("extra_options must contain a JSON object")?;
                ensure!(
                    !extra.contains_key("extra_options"),
                    "extra_options cannot contain itself"
                );
                // Explicit overrides win over HA's persisted/default options.
                object.extend(extra.clone());
            }
        }
        let mut options: AppOptions = serde_json::from_value(document.clone())
            .context("JSON schema mismatch in options file")?;
        options.camera_recording_storage_root = resolve_recording_storage_root(
            document
                .get("camera_recording_storage_root")
                .and_then(serde_json::Value::as_str),
            std::env::var("CAMERA_RECORDING_STORAGE_ROOT")
                .ok()
                .as_deref(),
        );

        // Бизнес-валидация
        ensure!(!options.bot_token.is_empty(), "bot_token cannot be empty");
        ensure!(
            options.root_user != 0,
            "root_user must be a valid Telegram ID"
        );
        ensure!(
            options.delete_notification_messages_timeout_s <= 86400,
            "delete_notification_messages_timeout_s must be 0..=86400 seconds"
        );
        ensure!(
            options.background_maintenance_interval_s > 0,
            "background_maintenance_interval_s must be greater than 0"
        );
        ensure!(
            options.event_refresh_min_interval_s > 0,
            "event_refresh_min_interval_s must be greater than 0"
        );
        ensure!(
            session_expiration_cutoff(chrono::Utc::now(), options.session_ttl_hours).is_some(),
            "session_ttl_hours must be positive and produce a representable expiration cutoff"
        );
        ensure!(
            options.telegram_retry_after_extra_delay_s <= 60,
            "telegram_retry_after_extra_delay_s must be 60 seconds or less"
        );
        ensure!(
            !options.camera_clip_intervals_s.is_empty(),
            "camera_clip_intervals_s cannot be empty"
        );
        ensure!(
            options
                .camera_clip_intervals_s
                .iter()
                .all(|seconds| (1..=120).contains(seconds)),
            "camera_clip_intervals_s values must be between 1 and 120 seconds"
        );
        ensure!(
            (1..=120).contains(&options.camera_default_clip_s),
            "camera_default_clip_s must be between 1 and 120 seconds"
        );
        ensure!(
            (5..=3600).contains(&options.camera_recording_max_tail_seconds),
            "camera_recording_max_tail_seconds must be between 5 and 3600 seconds"
        );
        ensure!(
            (30..=3600).contains(&options.camera_recording_max_segment_seconds),
            "camera_recording_max_segment_seconds must be between 30 and 3600 seconds"
        );
        ensure!(
            (1..=16).contains(&options.camera_recording_max_parallel_jobs),
            "camera_recording_max_parallel_jobs must be between 1 and 16"
        );
        ensure!(
            !options.camera_recording_storage_root.trim().is_empty(),
            "camera_recording_storage_root cannot be empty"
        );
        ensure!(
            (10..=300).contains(&options.voice_pending_ttl_s),
            "voice_pending_ttl_s must be between 10 and 300 seconds"
        );
        ensure!(
            (1..=50).contains(&options.voice_max_audio_size_mb),
            "voice_max_audio_size_mb must be between 1 and 50"
        );
        ensure!(
            (1..=VOICE_MAX_DURATION_S).contains(&options.voice_max_audio_duration_s),
            "voice_max_audio_duration_s must be between 1 and 120 seconds"
        );
        ensure!(
            (5..=300).contains(&options.voice_stt_timeout_s),
            "voice_stt_timeout_s must be between 5 and 300 seconds"
        );
        ensure!(
            VOICE_PCM_SAMPLE_RATE.contains(&options.voice_stt_sample_rate),
            "voice_stt_sample_rate must be between 8000 and 48000"
        );

        Ok(options)
    }
}

fn default_delete_notification_messages_timeout_s() -> u64 {
    60
}

fn default_background_maintenance_interval_s() -> u64 {
    15
}

fn default_event_refresh_min_interval_s() -> u64 {
    5
}

pub(crate) fn session_expiration_cutoff(
    now: chrono::DateTime<chrono::Utc>,
    ttl_hours: u64,
) -> Option<chrono::DateTime<chrono::Utc>> {
    let hours = i64::try_from(ttl_hours).ok().filter(|&hours| hours > 0)?;
    now.checked_sub_signed(chrono::TimeDelta::try_hours(hours)?)
}

fn default_session_ttl_hours() -> u64 {
    24
}

fn default_telegram_retry_after_extra_delay_s() -> u64 {
    1
}

fn default_camera_clip_intervals_s() -> Vec<u32> {
    vec![5, 10, 15, 30]
}

fn default_camera_default_clip_s() -> u32 {
    10
}

fn default_camera_recording_max_tail_seconds() -> u32 {
    300
}

fn default_camera_recording_max_segment_seconds() -> u32 {
    300
}

fn default_camera_recording_max_parallel_jobs() -> usize {
    4
}

fn default_camera_recording_storage_root() -> String {
    "data/recordings".to_string()
}

fn resolve_recording_storage_root(json: Option<&str>, environment: Option<&str>) -> String {
    json.or(environment)
        .map(str::to_owned)
        .unwrap_or_else(default_camera_recording_storage_root)
}

fn default_true() -> bool {
    true
}

fn default_voice_stt_sample_rate() -> u32 {
    16_000
}

fn default_voice_pending_ttl_s() -> u64 {
    60
}

fn default_voice_max_audio_size_mb() -> u64 {
    10
}

fn default_voice_max_audio_duration_s() -> u32 {
    30
}

fn default_voice_stt_timeout_s() -> u64 {
    45
}

/// Гибкий десериализатор для u64.
/// Поддерживает форматы: 12345 и "12345".
fn flexible_u64<'de, D>(deserializer: D) -> std::result::Result<u64, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrInt {
        Str(String),
        Int(u64),
    }

    match StringOrInt::deserialize(deserializer)? {
        StringOrInt::Int(i) => Ok(i),
        StringOrInt::Str(s) => s.parse::<u64>().map_err(serde::de::Error::custom),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_ttl_rejects_the_first_unrepresentable_expiration() {
        let now = chrono::Utc::now();
        let maximum = (now - chrono::DateTime::<chrono::Utc>::MIN_UTC).num_hours() as u64;
        let options = |hours| {
            AppOptions::from_json(
                &serde_json::json!({"bot_token":"token", "root_user":42, "session_ttl_hours": hours})
                    .to_string(),
            )
        };
        assert_eq!(options(maximum).unwrap().session_ttl_hours, maximum);
        for invalid in [0, maximum + 1, u64::MAX] {
            assert!(options(invalid)
                .unwrap_err()
                .to_string()
                .contains("session_ttl_hours"));
        }
    }

    #[test]
    fn extra_options_override_defaults_and_preserve_typed_values() {
        let options = AppOptions::from_json(
            &serde_json::json!({
                "bot_token": "token",
                "root_user": "42",
                "html_widgets_enabled": false,
                "camera_recording_storage_root": "base/archive",
                "extra_options": serde_json::json!({
                    "html_widgets_enabled": true,
                    "camera_clip_intervals_s": [7, 20],
                    "camera_recording_storage_root": "custom/archive",
                    "delete_notification_messages_timeout_s": 0,
                    "voice_ha_pipeline_id": null
                }).to_string()
            })
            .to_string(),
        )
        .unwrap();
        assert!(options.html_widgets_enabled);
        assert_eq!(options.root_user, 42);
        assert_eq!(options.camera_clip_intervals_s, [7, 20]);
        assert_eq!(options.camera_recording_storage_root, "custom/archive");
        assert_eq!(options.delete_notification_messages_timeout_s, 0);
        assert_eq!(options.voice_ha_pipeline_id, None);
        assert_eq!(options.session_ttl_hours, 24);
    }

    #[test]
    fn extra_options_allow_empty_input() {
        for extra in ["", "  \n", "{}"] {
            let options = AppOptions::from_json(
                &serde_json::json!({
                    "bot_token": "token", "root_user": 42, "extra_options": extra
                })
                .to_string(),
            )
            .unwrap();
            assert!(!options.html_widgets_enabled);
            assert_eq!(options.camera_default_clip_s, 10);
        }
        assert!(AppOptions::from_json(r#"{"bot_token":"token","root_user":42}"#).is_ok());
    }

    #[test]
    fn extra_options_reject_invalid_shapes_types_names_and_ranges() {
        for extra in [
            serde_json::json!({"html_widgets_enabled": true}),
            serde_json::Value::Null,
            serde_json::json!("not json"),
            serde_json::json!("[]"),
            serde_json::json!(r#"{"extra_options":"{}"}"#),
            serde_json::json!(r#"{"html_widget_enabled":true}"#),
            serde_json::json!(r#"{"html_widgets_enabled":"true"}"#),
            serde_json::json!(r#"{"camera_clip_intervals_s":[0]}"#),
            serde_json::json!(r#"{"delete_notification_messages_timeout_s":86401}"#),
            serde_json::json!(r#"{"root_user":0}"#),
        ] {
            let result = AppOptions::from_json(
                &serde_json::json!({
                    "bot_token": "token", "root_user": 42, "extra_options": extra
                })
                .to_string(),
            );
            assert!(result.is_err(), "Invalid extra_options accepted: {extra}");
        }
    }

    #[test]
    fn archive_path_precedence_preserves_explicit_json() {
        for (json, env, expected) in [
            (
                Some("relative/archive"),
                Some("/data/recordings"),
                "relative/archive",
            ),
            (
                Some("/custom/archive"),
                Some("/data/recordings"),
                "/custom/archive",
            ),
            (None, Some("/data/recordings"), "/data/recordings"),
            (None, None, "data/recordings"),
            (Some(""), Some("/data/recordings"), ""),
        ] {
            assert_eq!(resolve_recording_storage_root(json, env), expected);
        }
    }

    #[test]
    fn options_use_refresh_defaults_for_legacy_json() {
        let options: AppOptions = serde_json::from_str(
            r#"{
                "bot_token": "token",
                "root_user": "42"
            }"#,
        )
        .expect("options should parse");

        assert_eq!(options.background_maintenance_interval_s, 15);
        assert_eq!(options.delete_notification_messages_timeout_s, 60);
        assert_eq!(options.event_refresh_min_interval_s, 5);
        assert_eq!(options.session_ttl_hours, 24);
        assert_eq!(options.telegram_retry_after_extra_delay_s, 1);
        assert_eq!(options.default_language, Language::Ru);
        assert_eq!(options.camera_clip_intervals_s, vec![5, 10, 15, 30]);
        assert_eq!(options.camera_default_clip_s, 10);
        assert_eq!(options.camera_recording_max_tail_seconds, 300);
        assert_eq!(options.camera_recording_max_segment_seconds, 300);
        assert_eq!(options.camera_recording_max_parallel_jobs, 4);
        assert_eq!(options.camera_recording_storage_root, "data/recordings");
        assert!(!options.voice_enabled);
        assert!(!options.ha_mock_enabled);
        assert_eq!(options.voice_stt_provider, VoiceSttProvider::HaPipeline);
        assert_eq!(
            options.voice_command_engine,
            VoiceCommandEngine::LocalParser
        );
        assert_eq!(options.voice_ha_pipeline_id, None);
        assert_eq!(options.voice_stt_sample_rate, 16_000);
        assert!(options._legacy_voice_confirm_dangerous);
        assert_eq!(options.voice_pending_ttl_s, 60);
        assert_eq!(options.voice_max_audio_size_mb, 10);
        assert_eq!(options.voice_max_audio_duration_s, 30);
        assert_eq!(options.voice_stt_timeout_s, 45);
        assert!(options.voice_show_recognized_text);
        assert_eq!(options.voice_response_format, VoiceResponseFormat::Text);

        let legacy: AppOptions = serde_json::from_value(serde_json::json!({
            "bot_token": "token",
            "root_user": "42",
            "voice_confirm_dangerous": false,
        }))
        .expect("legacy configuration should parse");
        assert!(!legacy._legacy_voice_confirm_dangerous);
    }

    #[test]
    fn options_accept_english_default_language() {
        let options: AppOptions = serde_json::from_str(
            r#"{
                "bot_token": "token",
                "root_user": 42,
                "default_language": "en"
            }"#,
        )
        .expect("options should parse");

        assert_eq!(options.default_language, Language::En);
    }

    #[test]
    fn options_accept_ha_conversation_alias() {
        let options: AppOptions = serde_json::from_str(
            r#"{
                "bot_token": "token",
                "root_user": 42,
                "voice_command_engine": "ha_conversation"
            }"#,
        )
        .expect("options should parse");

        assert_eq!(
            options.voice_command_engine,
            VoiceCommandEngine::HaConversationFull
        );
    }
}
