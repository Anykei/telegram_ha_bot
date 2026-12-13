use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use crate::ha::HomeAssistantClient;
use crate::i18n::Language;
use crate::options::{VoiceCommandEngine, VoiceResponseFormat, VoiceSttProvider};
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use serde::Deserialize;
use tokio::sync::{mpsc, Mutex, RwLock};

pub struct UserSession {
    pub last_menu_id: i32,
    pub current_context: String,
    pub ui_message_mode: UiMessageMode,
    pub header_entities: HashSet<String>,
    pub recording_rule_wizard: Option<crate::bot::recording_rule_wizard::RecordingRuleWizard>,
    pub last_ui_refresh_at: Option<DateTime<Utc>>,
    pub ui_refresh_blocked_until: Option<DateTime<Utc>>,
    pub last_seen_at: DateTime<Utc>,
    pub last_persisted_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiMessageMode {
    Unknown,
    Photo,
    Text,
    Html,
}

impl UserSession {
    pub fn is_ui_refresh_blocked(&self, now: DateTime<Utc>) -> bool {
        self.ui_refresh_blocked_until
            .map(|blocked_until| blocked_until > now)
            .unwrap_or(false)
    }
}

pub struct DialogueAdmission {
    pub(crate) generation: String,
    pub(crate) form: Option<Arc<FormAnchor>>,
    pub(crate) input_suspended: bool,
    opening_form: Option<FormAnchor>,
    pub(crate) reviewed_confirmations: HashMap<i64, Arc<ReviewedConfirmationDelivery>>,
}

pub(crate) struct ReviewedConfirmationDelivery {
    pub(crate) scope: [u8; 16],
    pub(crate) claimed: AtomicBool,
}

impl DialogueAdmission {
    pub(crate) fn new(generation: String) -> Self {
        Self {
            generation,
            form: None,
            input_suspended: false,
            opening_form: None,
            reviewed_confirmations: HashMap::new(),
        }
    }

    pub(crate) fn has_pending_form_opening(&self) -> bool {
        self.opening_form
            .as_ref()
            .is_some_and(FormAnchor::transition_is_pending)
    }

    pub(crate) fn finish_form_opening(&mut self) {
        self.opening_form = None;
    }
}

pub(crate) struct FormTransition(Arc<AtomicUsize>);

impl Drop for FormTransition {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) struct FormAnchor {
    pub(crate) message: i32,
    pub(crate) context: String,
    transitions: Arc<AtomicUsize>,
}

impl FormAnchor {
    pub(crate) fn new(message: i32, context: String) -> Self {
        Self {
            message,
            context,
            transitions: Arc::default(),
        }
    }

    fn matches(&self, session: &UserSession) -> bool {
        self.message == session.last_menu_id && self.context == session.current_context
    }

    fn begin_transition(&self) -> FormTransition {
        self.transitions.fetch_add(1, Ordering::AcqRel);
        FormTransition(self.transitions.clone())
    }

    fn transition_is_pending(&self) -> bool {
        self.transitions.load(Ordering::Acquire) != 0
    }
}

pub struct AppConfig {
    pub html_ui: crate::bot::html_ui::HtmlUi,
    pub ha_client: Arc<dyn HomeAssistantClient>,
    pub ha_current_states: Option<Arc<crate::ha::CurrentStates>>,
    pub ha_url: String,
    pub ha_token: String,
    pub db: sqlx::SqlitePool,
    pub root_user: u64,

    // pub delete_chart_timeout_s: u64,
    // pub delete_help_messages_timeout_s: u64,
    /// Zero keeps notifications in the chat until the user deletes them.
    pub delete_notification_messages_timeout_s: u64,
    // pub delete_error_messages_timeout_s: u64,
    pub ttl_notifications: u64,
    pub background_maintenance_interval_s: u64,
    pub event_refresh_min_interval_s: u64,
    pub session_ttl_hours: u64,
    pub telegram_retry_after_extra_delay_s: u64,
    pub default_language: Language,
    pub camera_default_clip_s: u32,
    pub camera_clip_intervals_s: Vec<u32>,
    pub camera_recording_max_tail_seconds: u32,
    pub camera_recording_max_segment_seconds: u32,
    pub camera_recording_max_parallel_jobs: usize,
    pub camera_recording_storage_root: String,
    pub camera_recording_tx: mpsc::Sender<crate::core::camera_recording::RecordingJob>,
    pub(crate) camera_recording_recovery: crate::core::camera_recording::RecordingRecovery,
    pub voice_enabled: bool,
    pub voice_stt_provider: VoiceSttProvider,
    pub voice_command_engine: VoiceCommandEngine,
    pub voice_ha_pipeline_id: Option<String>,
    pub voice_stt_sample_rate: u32,
    pub voice_pending_ttl_s: u64,
    pub voice_max_audio_size_mb: u64,
    pub voice_max_audio_duration_s: u32,
    pub voice_stt_timeout_s: u64,
    pub voice_show_recognized_text: bool,
    pub voice_response_format: VoiceResponseFormat,

    pub sessions: DashMap<u64, UserSession>,
    pub admission_lifecycle: Mutex<()>,
    pub dialogue_generations: DashMap<u64, DialogueAdmission>,
    pub active_dialogues: DashMap<u64, crate::bot::handlers::MyDialogue>,
    pub ui_locks: DashMap<u64, Arc<Mutex<()>>>,
    pub view_updates: DashMap<u64, Arc<tokio_util::sync::CancellationToken>>,
    pub climate_controls: crate::core::climate_control::ClimateControls,
    pub recording_sends_in_progress: DashMap<(u64, i64), DateTime<Utc>>,

    pub name_aliases: DashMap<String, String>,
    pub state_aliases: DashMap<String, std::collections::HashMap<String, String>>,
    pub ui_background_cache: Mutex<crate::core::ui_background::UiBackgroundState>,
    pub camera_snapshot_cache: Mutex<HashMap<i64, CameraSnapshotCache>>,
    pub camera_pre_roll_registry: Arc<crate::core::camera_pre_roll::CameraPreRollRegistry>,
    pub runtime_status: RwLock<RuntimeStatus>,
    pub notification_delivery: crate::core::notification_delivery::NotificationDelivery,
}

impl AppConfig {
    pub(crate) fn begin_form_transition(
        &self,
        user: u64,
        source_message: Option<i32>,
        opens_form: bool,
    ) -> Option<FormTransition> {
        let mut admission = self.dialogue_generations.get_mut(&user)?;
        if !crate::db::user::request_admission_matches(user, &admission.generation) {
            return None;
        }
        let session = self.sessions.get(&user)?;
        if source_message.is_some_and(|message| message != session.last_menu_id) {
            return None;
        }
        if let Some(form) = admission
            .form
            .as_ref()
            .filter(|form| form.matches(&session))
        {
            return Some(form.begin_transition());
        }
        if !opens_form {
            return None;
        }
        if admission
            .opening_form
            .as_ref()
            .is_none_or(|form| !form.matches(&session))
        {
            admission.opening_form = Some(FormAnchor::new(
                session.last_menu_id,
                session.current_context.clone(),
            ));
        }
        admission
            .opening_form
            .as_ref()
            .map(FormAnchor::begin_transition)
    }

    pub(crate) fn form_transition_is_pending(&self, user: u64, generation: &str) -> bool {
        self.dialogue_generations
            .get(&user)
            .is_some_and(|admission| {
                admission.generation == generation
                    && self.sessions.get(&user).is_some_and(|session| {
                        admission
                            .form
                            .as_deref()
                            .filter(|form| form.matches(&session))
                            .or_else(|| {
                                admission
                                    .opening_form
                                    .as_ref()
                                    .filter(|form| form.matches(&session))
                            })
                            .is_some_and(FormAnchor::transition_is_pending)
                    })
            })
    }

    pub(crate) fn published_form_is_current(&self, user: u64) -> bool {
        let Some(admission) = self.dialogue_generations.get(&user) else {
            return false;
        };
        admission.form.as_ref().is_some_and(|form| {
            self.sessions
                .get(&user)
                .is_some_and(|session| form.matches(&session))
        })
    }

    pub(crate) fn clear_form_binding(&self, user: u64) -> bool {
        self.dialogue_generations
            .get_mut(&user)
            .is_some_and(|mut admission| admission.form.take().is_some())
    }

    /// Background refreshes must not supersede accepted navigation or each other.
    pub fn try_begin_view_update(
        &self,
        user_id: u64,
    ) -> Option<Arc<tokio_util::sync::CancellationToken>> {
        use dashmap::mapref::entry::Entry;
        match self.view_updates.entry(user_id) {
            Entry::Occupied(_) => None,
            Entry::Vacant(entry) => {
                let token = Arc::new(tokio_util::sync::CancellationToken::new());
                entry.insert(token.clone());
                Some(token)
            }
        }
    }

    pub fn begin_view_update(&self, user_id: u64) -> Arc<tokio_util::sync::CancellationToken> {
        let token = Arc::new(tokio_util::sync::CancellationToken::new());
        if let Some(previous) = self.view_updates.insert(user_id, token.clone()) {
            previous.cancel();
        }
        token
    }

    pub fn cancel_view_update(&self, user_id: u64) {
        if let Some((_, token)) = self.view_updates.remove(&user_id) {
            token.cancel();
            self.notification_delivery
                .refreshes
                .notify_view_update_finished();
        }
    }

    pub fn finish_view_update(
        &self,
        user_id: u64,
        token: &Arc<tokio_util::sync::CancellationToken>,
    ) {
        if self
            .view_updates
            .remove_if(&user_id, |_, current| Arc::ptr_eq(current, token))
            .is_some()
        {
            self.notification_delivery
                .refreshes
                .notify_view_update_finished();
        }
    }

    pub fn ui_lock_for(&self, user_id: u64) -> Arc<Mutex<()>> {
        self.ui_locks
            .entry(user_id)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    pub fn start_recording_send(&self, user_id: u64, session_id: i64) -> bool {
        use dashmap::mapref::entry::Entry;

        match self
            .recording_sends_in_progress
            .entry((user_id, session_id))
        {
            Entry::Occupied(_) => false,
            Entry::Vacant(entry) => {
                entry.insert(Utc::now());
                true
            }
        }
    }

    pub fn finish_recording_send(&self, user_id: u64, session_id: i64) {
        self.recording_sends_in_progress
            .remove(&(user_id, session_id));
    }

    pub fn is_recording_send_in_progress(&self, user_id: u64, session_id: i64) -> bool {
        self.recording_sends_in_progress
            .contains_key(&(user_id, session_id))
    }

    pub fn state_alias_for_display(
        &self,
        entity_id: &str,
        state: &str,
        inverted: bool,
    ) -> Option<String> {
        let aliases = self.state_aliases.get(entity_id)?;

        aliases.get(state).cloned().or_else(|| {
            let logical_state =
                crate::core::presentation::StateFormatter::logical_state(state, inverted);
            aliases.get(&logical_state).cloned()
        })
    }

    pub fn set_state_alias_cache(&self, entity_id: &str, state: &str, alias: String) {
        let mut aliases = self.state_aliases.entry(entity_id.to_string()).or_default();
        aliases.insert(state.to_string(), alias);
    }

    pub fn remove_state_alias_cache(&self, entity_id: &str, state: &str) {
        if let Some(mut aliases) = self.state_aliases.get_mut(entity_id) {
            aliases.remove(state);
            if aliases.is_empty() {
                drop(aliases);
                self.state_aliases.remove(entity_id);
            }
        }
    }
}

#[derive(Deserialize, Debug, Clone)]
pub struct NotificationData {
    pub human_state: String,
    pub recipients: Vec<i64>,
    #[serde(default)]
    pub critical: bool,
    pub scope: NotificationScope,
}

#[derive(Deserialize, Debug, Clone)]
pub enum NotificationScope {
    Device(String),
    Camera(i64),
}

#[derive(Debug, Clone)]
pub struct UiBackgroundCache {
    pub camera_id: i64,
    pub captured_at: Option<DateTime<Utc>>,
    pub failed_at: Option<DateTime<Utc>>,
    pub last_warned_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub bytes: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub struct CameraSnapshotCache {
    pub captured_at: Option<DateTime<Utc>>,
    pub failed_at: Option<DateTime<Utc>>,
    pub last_warned_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub bytes: Option<Vec<u8>>,
    pub refreshing: bool,
}

#[derive(Debug, Clone, Default)]
pub struct RuntimeStatus {
    pub ha_events_processed: u64,
    pub ha_rule_failures: u64,
    pub ha_events_queued: usize,
    pub notification_overflow: u64,
    pub notifications_queued: usize,
    pub notifications_active: usize,
    pub notifications_failed: u64,
    pub ui_refresh_queued: usize,
    pub ui_refresh_overflow: u64,
    pub last_maintenance_tick_at: Option<DateTime<Utc>>,
    pub last_ha_sync_at: Option<DateTime<Utc>>,
    pub last_ha_sync_error: Option<String>,
    pub shutdown_requested_at: Option<DateTime<Utc>>,
    pub shutdown_reason: Option<String>,
}
