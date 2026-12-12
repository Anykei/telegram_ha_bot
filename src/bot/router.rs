use crate::bot::models::View;
use crate::bot::recording_rule_wizard::WizardTriggerMode;
use crate::bot::screens::room;
use crate::core::devices::{ChartParams, InputIntent, InteractionResult};
use crate::core::types::RoomViewMode;
use crate::core::{devices, HeaderItem};
use crate::db;
use crate::i18n::{t, Language};
use crate::models::AppConfig;
use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use teloxide::types::InlineKeyboardMarkup;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};

#[derive(Clone)]
pub struct RenderContext {
    pub displayed_resources:
        Arc<std::sync::Mutex<std::collections::BTreeSet<crate::core::types::DisplaySource>>>,
    pub user_id: u64,
    pub admission_generation: String,
    pub config: Arc<AppConfig>,
    pub notifications: Vec<HeaderItem>,
    pub is_admin: bool,
    pub lang: Language,
    pub settings_origin: SettingsOrigin,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsOrigin {
    Home,
    Admin,
}

#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub enum State {
    #[default]
    Idle,
    WaitingForName {
        device_id: i64,
        room_id: i64,
    },
    WaitingForStateAlias {
        device_id: i64,
        original_state: String,
        room_id: i64,
    },
    WaitingForGraphInterval {
        device_id: i64,
        room_id: i64,
    },
    BackupDb {
        path: String,
    },
    AddUser {
        user_id: i64,
    },
    DeleteUser {
        user_id: i64,
    },
    AddCamera {
        room_id: i64,
    },
    AddRecordingRule {
        room_id: i64,
    },
    AddRecordingRuleGroup {
        room_id: Option<i64>,
    },
    AddRecordingRuleGroupForWizard,
    AddRecordingRuleGroupForEdit {
        room_id: i64,
        rule_id: i64,
    },
    RenameRecordingRuleGroup {
        room_id: Option<i64>,
        group_id: i64,
    },
    AddActionGroup,
    RenameActionGroup {
        group_id: i64,
    },
    RenameHaNativeTarget {
        target_id: i64,
    },
    AddActionScheduleTime {
        target: db::action_groups::ActionTargetRef,
        command: db::action_groups::ActionScheduleCommand,
    },
    EditActionScheduleTime {
        target: db::action_groups::ActionTargetRef,
        schedule_id: i64,
    },
    EditRecordingRule {
        room_id: i64,
        rule_id: i64,
    },
    EditRecordingRuleNumber {
        room_id: i64,
        rule_id: i64,
        field: RecordingRuleEditField,
    },
    EditRecordingRuleActiveTime {
        room_id: i64,
        rule_id: i64,
    },
    EditRecordingRuleConditionValue {
        room_id: i64,
        rule_id: i64,
        device_id: i64,
        operator: db::camera_recording_rules::ConditionOperator,
    },
    RecordingRuleWizardSourceValue {
        mode: WizardTriggerMode,
    },
    RecordingRuleWizardActiveTimeValue,
    RecordingRuleWizardConditionValue,
    PersonalQuietHours,
    ExactTemperature {
        room_id: i64,
        device_id: i64,
    },
    ScheduleDraftTime {
        id: i64,
        revision: i64,
    },
    EditUserAlias {
        user_id: u64,
    },
    WaitingForNameDraft {
        device_id: i64,
        room_id: i64,
        draft_id: i64,
    },
}

impl State {
    /// Создает стейт из интента, обогащая его необходимыми ID.
    pub fn from_intent(intent: InputIntent, device_id: i64, room_id: i64) -> Self {
        match intent {
            InputIntent::DefineGraphInterval { .. } => {
                State::WaitingForGraphInterval { device_id, room_id }
            }
        }
    }
}

impl From<devices::InputIntent> for State {
    fn from(intent: devices::InputIntent) -> Self {
        use crate::core::devices::InputIntent;

        match intent {
            InputIntent::DefineGraphInterval { device_id, room_id } => {
                State::WaitingForGraphInterval { device_id, room_id }
            }
        }
    }
}

#[derive(Default, Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum DeviceCmd {
    #[default]
    Toggle,
    TurnOn,
    TurnOff,
    SetLevel(u8),
    SetTemp(f32),
    ShowChart {
        h: u32,
        o: i32,
    },
    EnterManualInput,
    // Append variants to preserve existing postcard callback encodings.
    AdjustTemp(i8),
    ShowChartRange {
        start: i64,
        end: i64,
    },
    OpenChartRange,
    EditChartRange {
        draft: u64,
        edit: ChartRangeEdit,
    },
    ExportChart,
    EditTemperature,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum ChartRangeEdit {
    Read,
    Overview,
    Date(bool),
    Time(bool),
    Month(i8),
    Day(u8),
    Hour(u8),
    Minute(u8),
    Nudge(i8),
    Apply,
    Cancel,
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub enum RecordingRuleEditField {
    TailSeconds,
    MaxSegmentSeconds,
    CooldownSeconds,
    RetentionDays,
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq, Eq)]
pub enum RecordingRuleActiveTimePreset {
    Always,
    Night,
    Day,
}

impl RecordingRuleEditField {
    pub fn title(self) -> &'static str {
        match self {
            Self::TailSeconds => "Писать после события",
            Self::MaxSegmentSeconds => "Длина файла",
            Self::CooldownSeconds => "Пауза после записи",
            Self::RetentionDays => "Время хранения",
        }
    }

    pub fn unit(self) -> &'static str {
        match self {
            Self::RetentionDays => "д",
            _ => "с",
        }
    }
}

impl From<DeviceCmd> for devices::DeviceAction {
    fn from(cmd: DeviceCmd) -> Self {
        use crate::core::devices::DeviceAction;
        match cmd {
            DeviceCmd::Toggle => DeviceAction::Toggle,
            DeviceCmd::TurnOn => DeviceAction::TurnOn,
            DeviceCmd::TurnOff => DeviceAction::TurnOff,
            DeviceCmd::SetLevel(v) => DeviceAction::SetLevel(v),
            DeviceCmd::SetTemp(v) => DeviceAction::SetTemperature(v),
            DeviceCmd::AdjustTemp(v) => DeviceAction::AdjustTemperature(v),
            DeviceCmd::ShowChart { h, o } => DeviceAction::GenerateChart(ChartParams {
                period_hours: h,
                offset_hours: o,
            }),
            DeviceCmd::EnterManualInput => DeviceAction::EnterManualInput,
            // Read-only chart routes are intercepted before device interaction.
            DeviceCmd::EditTemperature
            | DeviceCmd::ShowChartRange { .. }
            | DeviceCmd::OpenChartRange
            | DeviceCmd::ExportChart
            | DeviceCmd::EditChartRange { .. } => DeviceAction::GenerateChart(ChartParams {
                period_hours: 24,
                offset_hours: 0,
            }),
        }
    }
}

#[derive(Default, Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Payload {
    #[default]
    Home,
    Control(ControlPayload),
    Settings(SettingsPayload),
    Camera(CameraPayload),
    Admin(AdminPayload),
    InDev,
    Command(CommandPayload),
    AdminSettings(SettingsPayload),
    TextPage {
        screen: i64,
        page: u16,
    },
    Help,
    Personal(super::personal::PersonalPayload),
    TemperatureInput {
        room: i64,
        device: i64,
    },
    DeviceDetails {
        room: i64,
        device: i64,
    },
    Schedule(super::schedule_drafts::SchedulePayload),
    GroupDevices {
        group: i64,
        page: u16,
    },
    // Append only: preserve existing postcard callback indices.
    HelpTopic(super::help::Topic),
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum ControlPayload {
    ListRooms,
    RoomDetail {
        room: i64,
    },
    DeviceControl {
        room: i64,
        device: i64,
    },
    QuickAction {
        room: i64,
        device: i64,
        cmd: DeviceCmd,
    },
    ActionGroups,
    ActionGroupDetail {
        group: i64,
    },
    ExecuteActionGroup {
        group: i64,
        command: db::action_groups::ActionGroupCommand,
    },
    HaNativeActionDetail {
        action: i64,
    },
    ExecuteHaNativeAction {
        action: i64,
    },
    // Append only: callback indices are persisted in Telegram messages.
    ReviewAction {
        id: i64,
    },
    ConfirmAction {
        id: i64,
    },
    CancelAction {
        id: i64,
    },
    RoomsPage {
        page: u16,
    },
    RoomPage {
        room: i64,
        page: u16,
    },
    ActionGroupsPage {
        page: u16,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum CameraPayload {
    ListCameras,
    CameraDetail {
        id: i64,
    },
    Snapshot {
        id: i64,
    },
    Clip {
        id: i64,
        seconds: u32,
    },
    RecordingArchive {
        camera: i64,
    },
    RecordingArchiveFiltered {
        camera: i64,
        filter: String,
    },
    RecordingSession {
        camera: i64,
        session: i64,
    },
    SendRecordingSegment {
        camera: i64,
        session: i64,
        segment: i64,
    },
    SendRecordingAll {
        camera: i64,
        session: i64,
    },
    ConfirmDeleteRecording {
        camera: i64,
        session: i64,
    },
    DeleteRecording {
        camera: i64,
        session: i64,
    },
    ToggleRecordingPin {
        camera: i64,
        session: i64,
    },
    StopRecording {
        camera: i64,
        session: i64,
    },
    RecordingGroupModes,
    RecordingGroupModeDetail {
        group: i64,
    },
    ToggleRecordingGroupMode {
        group: i64,
    },
    RecordingArchivePage {
        camera: i64,
        filter: String,
        page: u16,
    },
    ListCamerasPage {
        page: u16,
    },
    RecordingGroupModesPage {
        page: u16,
    },
    RecordingArchiveFilters {
        camera: i64,
    },
    RecordingArchiveRules {
        camera: i64,
        page: u16,
    },
    RecordingArchiveRule {
        camera: i64,
        rule: i64,
        page: u16,
    },
    CameraDetails {
        id: i64,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum CommandPayload {
    Confirm { id: i64 },
    Cancel { id: i64 },
    Choice { id: i64, page: u32 },
    Choose { id: i64, target: i64 },
    CancelChoice { id: i64 },
    Result { id: i64 },
    // Append to preserve existing postcard callback encodings.
    ConfirmReviewed { id: i64, scope: [u8; 16] },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum SettingsPayload {
    ListRooms,
    RoomDetail {
        room: i64,
    },
    DeviceDetail {
        room: i64,
        device: i64,
    },
    ToggleNotify {
        room: i64,
        device: i64,
    },
    ToggleHide {
        room: i64,
        device: i64,
    },
    EditName {
        room: i64,
        device: i64,
    },
    StateAliases {
        room: i64,
        device: i64,
    },
    EditStateAlias {
        room: i64,
        device: i64,
        state: String,
    },
    ResetStateAlias {
        room: i64,
        device: i64,
        state: String,
    },
    ToggleStateInversion {
        room: i64,
        device: i64,
    },
    ToggleCritical {
        room: i64,
        device: i64,
    },
    RoomsPage {
        page: u16,
    },
    RoomPage {
        room: i64,
        page: u16,
    },
    StateAliasEditContext {
        room: i64,
        device: i64,
        context: i64,
    },
    StateAliasResetContext {
        room: i64,
        device: i64,
        context: i64,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum AdminPayload {
    ListActions,
    ListUsers,
    Status,
    ConfirmBackup,
    CreateBackup,
    PromptAddUser,
    PromptDeleteUser,
    AddUser {
        id: u64,
    },
    CameraRooms,
    RoomCameras {
        room: i64,
    },
    RoomCameraDetail {
        room: i64,
        camera: i64,
    },
    RoomCameraSnapshot {
        room: i64,
        camera: i64,
    },
    RoomCameraClip {
        room: i64,
        camera: i64,
        seconds: u32,
    },
    PromptAddCamera {
        room: i64,
    },
    ConfirmDeleteCamera {
        room: i64,
        camera: i64,
    },
    DeleteCamera {
        room: i64,
        camera: i64,
    },
    RecordingRules {
        room: i64,
    },
    PromptAddRecordingRule {
        room: i64,
    },
    ToggleRecordingRule {
        room: i64,
        rule: i64,
    },
    ConfirmDeleteRecordingRule {
        room: i64,
        rule: i64,
    },
    DeleteRecordingRule {
        room: i64,
        rule: i64,
    },
    CycleRecordingDefaultRetention {
        room: i64,
    },
    CycleRecordingStorageQuota {
        room: i64,
    },
    UiBackground,
    SetUiBackgroundCamera {
        camera: Option<i64>,
    },
    CycleUiBackgroundInterval,
    UserProfile {
        id: u64,
    },
    CycleUserRole {
        id: u64,
    },
    CycleUserLanguage {
        id: u64,
    },
    ResetUserAccess {
        id: u64,
    },
    UserRooms {
        id: u64,
    },
    ToggleUserRoomAccess {
        id: u64,
        room: i64,
    },
    UserRoomDevices {
        id: u64,
        room: i64,
    },
    ToggleUserDeviceAccess {
        id: u64,
        room: i64,
        device: i64,
    },
    ToggleUserDeviceNotify {
        id: u64,
        room: i64,
        device: i64,
    },
    ConfirmDeleteUser {
        id: u64,
    },
    DeleteUser {
        id: u64,
    },
    RecordingRuleDetail {
        room: i64,
        rule: i64,
    },
    ToggleRecordingRuleDetail {
        room: i64,
        rule: i64,
    },
    PromptEditRecordingRule {
        room: i64,
        rule: i64,
    },
    ToggleRecordingRuleNotify {
        room: i64,
        rule: i64,
    },
    DuplicateRecordingRule {
        room: i64,
        rule: i64,
    },
    TestRecordingRule {
        room: i64,
        rule: i64,
    },
    ToggleRecordingRuleNoise {
        room: i64,
        rule: i64,
    },
    CameraHealth {
        room: i64,
        camera: i64,
    },
    CheckCameraHealth {
        room: i64,
        camera: i64,
    },
    ActivityLog {
        filter: ActivityLogFilter,
    },
    RecordingRuleGroups,
    RecordingRuleGroupsForRoom {
        room: i64,
    },
    RecordingRuleGroupDetail {
        group: i64,
    },
    RecordingRuleGroupDetailForRoom {
        room: i64,
        group: i64,
    },
    RecordingRuleGroupRules {
        group: i64,
        page: u16,
        filter: RecordingRuleGroupRulesFilter,
    },
    RecordingRuleGroupRulesForRoom {
        room: i64,
        group: i64,
        page: u16,
        filter: RecordingRuleGroupRulesFilter,
    },
    PromptCreateRecordingRuleGroup,
    PromptCreateRecordingRuleGroupForRoom {
        room: i64,
    },
    PromptCreateRecordingRuleGroupForWizard,
    PromptCreateRecordingRuleGroupForEdit {
        room: i64,
        rule: i64,
    },
    PromptRenameRecordingRuleGroup {
        group: i64,
    },
    PromptRenameRecordingRuleGroupForRoom {
        room: i64,
        group: i64,
    },
    ToggleRecordingRuleGroup {
        group: i64,
    },
    ToggleRecordingRuleGroupForRoom {
        room: i64,
        group: i64,
    },
    ToggleRecordingRuleGroupDetail {
        group: i64,
    },
    ToggleRecordingRuleGroupDetailForRoom {
        room: i64,
        group: i64,
    },
    ConfirmDeleteRecordingRuleGroup {
        group: i64,
    },
    ConfirmDeleteRecordingRuleGroupForRoom {
        room: i64,
        group: i64,
    },
    DeleteRecordingRuleGroup {
        group: i64,
    },
    DeleteRecordingRuleGroupForRoom {
        room: i64,
        group: i64,
    },
    CycleRecordingRuleGroupAccess {
        group: i64,
    },
    CycleRecordingRuleGroupAccessForRoom {
        room: i64,
        group: i64,
    },
    ToggleRecordingRuleGroupRule {
        group: i64,
        rule: i64,
        page: u16,
        filter: RecordingRuleGroupRulesFilter,
    },
    ToggleRecordingRuleGroupRuleForRoom {
        room: i64,
        group: i64,
        rule: i64,
        page: u16,
        filter: RecordingRuleGroupRulesFilter,
    },
    ToggleRuleGroupItem {
        room: i64,
        rule: i64,
        group: i64,
    },
    EnsureDefaultRuleGroups,
    EnsureDefaultRuleGroupsForRoom {
        room: i64,
    },
    EnsureDefaultRuleGroupsForWizard,
    EnsureDefaultRuleGroupsForEdit {
        room: i64,
        rule: i64,
    },
    ToggleUserVoice {
        id: u64,
    },
    CycleUserVoiceEngine {
        id: u64,
    },
    StartRecordingRuleWizard {
        room: i64,
    },
    WizardPickCamera {
        room: i64,
        camera: i64,
    },
    WizardSourcePage {
        page: u16,
    },
    WizardPickEntity {
        room: i64,
        camera: i64,
        device: i64,
    },
    WizardPickMode {
        room: i64,
        camera: i64,
        device: i64,
        mode: WizardTriggerMode,
    },
    WizardPickTail {
        room: i64,
        camera: i64,
        device: i64,
        mode: WizardTriggerMode,
        tail: u32,
    },
    WizardPickRetention {
        room: i64,
        camera: i64,
        device: i64,
        mode: WizardTriggerMode,
        tail: u32,
        retention: u32,
    },
    WizardPickGroup {
        room: i64,
        camera: i64,
        device: i64,
        mode: WizardTriggerMode,
        tail: u32,
        retention: u32,
        group: Option<i64>,
    },
    WizardCreateRule {
        room: i64,
        camera: i64,
        device: i64,
        mode: WizardTriggerMode,
        tail: u32,
        retention: u32,
        group: Option<i64>,
    },
    WizardAdvancedText {
        room: i64,
        camera: i64,
        device: i64,
        mode: WizardTriggerMode,
        tail: u32,
        retention: u32,
        group: Option<i64>,
    },
    WizardConditions,
    WizardAddCondition,
    WizardConditionEntityPage {
        page: u16,
    },
    WizardPickConditionEntity {
        device: i64,
    },
    WizardPickConditionOperator {
        operator: db::camera_recording_rules::ConditionOperator,
    },
    WizardRemoveCondition {
        index: u8,
    },
    WizardToggleLogic,
    WizardNextTail,
    WizardPickWizardTail {
        tail: u32,
    },
    WizardPickWizardRetention {
        retention: u32,
    },
    WizardActiveTime,
    WizardPickActiveTimePreset {
        preset: RecordingRuleActiveTimePreset,
    },
    WizardPromptActiveTimeCustom,
    WizardToggleGroup {
        group: i64,
    },
    WizardConfirmGroups,
    WizardCreateCurrentRule,
    WizardAdvancedCurrentText,
    RecordingRuleEditMenu {
        room: i64,
        rule: i64,
    },
    RecordingRuleEditSensors {
        room: i64,
        rule: i64,
    },
    PromptEditRecordingRuleNumber {
        room: i64,
        rule: i64,
        field: RecordingRuleEditField,
    },
    RecordingRuleEditActiveTime {
        room: i64,
        rule: i64,
    },
    SetRecordingRuleActiveTimePreset {
        room: i64,
        rule: i64,
        preset: RecordingRuleActiveTimePreset,
    },
    PromptRecordingRuleActiveTimeCustom {
        room: i64,
        rule: i64,
    },
    RecordingRuleActiveDays {
        room: i64,
        rule: i64,
    },
    ToggleRecordingRuleActiveDay {
        room: i64,
        rule: i64,
        day: u8,
    },
    CycleRecordingRuleLogic {
        room: i64,
        rule: i64,
    },
    RecordingRuleEditSensorPage {
        room: i64,
        rule: i64,
        page: u16,
    },
    RecordingRuleEditPickSensor {
        room: i64,
        rule: i64,
        device: i64,
    },
    RecordingRuleEditPickSensorOperator {
        room: i64,
        rule: i64,
        device: i64,
        operator: db::camera_recording_rules::ConditionOperator,
    },
    DeleteRecordingRuleCondition {
        room: i64,
        rule: i64,
        condition: i64,
    },
    WizardGroups,
    WizardCancel,
    RecordingRuleEditGroups {
        room: i64,
        rule: i64,
    },
    ToggleRecordingRuleEditGroupItem {
        room: i64,
        rule: i64,
        group: i64,
    },
    ActionGroups,
    ActionGroupDetail {
        group: i64,
    },
    PromptCreateActionGroup,
    PromptRenameActionGroup {
        group: i64,
    },
    ConfirmDeleteActionGroup {
        group: i64,
    },
    DeleteActionGroup {
        group: i64,
    },
    ActionGroupItems {
        group: i64,
        page: u16,
        filter: db::action_groups::ActionGroupItemsFilter,
    },
    ToggleActionGroupItem {
        group: i64,
        device: i64,
        page: u16,
        filter: db::action_groups::ActionGroupItemsFilter,
    },
    ToggleActionGroupAccess {
        group: i64,
    },
    ToggleActionGroupEnabled {
        group: i64,
    },
    ExecuteActionGroup {
        group: i64,
        command: db::action_groups::ActionGroupCommand,
    },
    HaNativeActionDetail {
        action: i64,
    },
    ToggleHaNativeActionAccess {
        action: i64,
    },
    ToggleHaNativeActionEnabled {
        action: i64,
    },
    PromptHaNativeActionAlias {
        action: i64,
    },
    ResetHaNativeActionAlias {
        action: i64,
    },
    ExecuteHaNativeAction {
        action: i64,
    },
    ActionSchedules {
        target: db::action_groups::ActionTargetRef,
    },
    ActionScheduleDetail {
        target: db::action_groups::ActionTargetRef,
        schedule: i64,
    },
    PromptCreateActionScheduleTime {
        target: db::action_groups::ActionTargetRef,
        command: db::action_groups::ActionScheduleCommand,
    },
    PromptEditActionScheduleTime {
        target: db::action_groups::ActionTargetRef,
        schedule: i64,
    },
    ToggleActionScheduleDay {
        target: db::action_groups::ActionTargetRef,
        schedule: i64,
        day: u8,
    },
    CycleActionScheduleCommand {
        target: db::action_groups::ActionTargetRef,
        schedule: i64,
    },
    ToggleActionScheduleEnabled {
        target: db::action_groups::ActionTargetRef,
        schedule: i64,
    },
    ConfirmDeleteActionSchedule {
        target: db::action_groups::ActionTargetRef,
        schedule: i64,
    },
    DeleteActionSchedule {
        target: db::action_groups::ActionTargetRef,
        schedule: i64,
    },
    ToggleRecordingRulePreRoll {
        room: i64,
        rule: i64,
    },
    ToggleUserQuietHours {
        id: u64,
    },
    ActionGroupsPage {
        page: u16,
    },
    RoomCamerasPage {
        room: i64,
        page: u16,
    },
    // Append only: persisted callback indices must stay stable.
    WizardDraft {
        id: i64,
        revision: i64,
        action: Box<AdminPayload>,
    },
    WizardResume {
        id: i64,
    },
    WizardNew {
        room: i64,
    },

    ListUsersPage {
        page: u16,
    },
    EditUserAlias {
        id: u64,
    },
    WizardActiveDays,
    WizardToggleActiveDay {
        day: u8,
    },
    WizardTogglePreRoll,
    InheritUserDeviceAccess {
        id: u64,
        room: i64,
        device: i64,
    },
    SetCameraManualArchive {
        room: i64,
        camera: i64,
        enabled: bool,
    },
    SetUiBackgroundRtspFallback {
        camera: i64,
        enabled: bool,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub enum ActivityLogFilter {
    All,
    Errors,
    Cameras,
    Devices,
    Recording,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingRuleGroupRulesFilter {
    All,
    Selected,
    Unselected,
}

impl SettingsPayload {
    fn for_refresh(&self) -> Self {
        match self {
            Self::ToggleNotify { room, device }
            | Self::ToggleHide { room, device }
            | Self::ToggleStateInversion { room, device }
            | Self::ToggleCritical { room, device } => Self::DeviceDetail {
                room: *room,
                device: *device,
            },
            Self::ResetStateAlias { room, device, .. }
            | Self::StateAliasResetContext { room, device, .. } => Self::StateAliases {
                room: *room,
                device: *device,
            },
            _ => self.clone(),
        }
    }
}

impl RenderContext {
    pub fn track_source(&self, source: crate::core::types::DisplaySource) {
        self.displayed_resources
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(source);
    }

    pub fn track_device(&self, id: i64, entity_id: &str) {
        self.displayed_resources
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(crate::core::types::DisplaySource::Device {
                id,
                entity_id: entity_id.to_owned(),
            });
    }

    pub fn track_camera(&self, id: i64) {
        self.displayed_resources
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(crate::core::types::DisplaySource::Camera { id });
    }

    pub fn track_room(&self, id: i64) {
        self.displayed_resources
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(crate::core::types::DisplaySource::Room { id });
    }

    pub fn track_group(&self, id: i64) {
        self.displayed_resources
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(crate::core::types::DisplaySource::ActionGroup { id });
    }

    pub fn track_recording_group(&self, id: i64) {
        self.track_source(crate::core::types::DisplaySource::RecordingGroup { id });
    }

    pub fn track_native(&self, id: i64, entity_id: &str) {
        self.displayed_resources
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(crate::core::types::DisplaySource::HaNative {
                id,
                entity_id: entity_id.to_owned(),
            });
    }
    pub fn settings_payload(&self, payload: SettingsPayload) -> Payload {
        match self.settings_origin {
            SettingsOrigin::Home => Payload::Settings(payload),
            SettingsOrigin::Admin => Payload::AdminSettings(payload),
        }
    }

    pub fn settings_root_back_payload(&self) -> Payload {
        match self.settings_origin {
            SettingsOrigin::Home => Payload::Home,
            SettingsOrigin::Admin => Payload::Admin(AdminPayload::ListActions),
        }
    }
}

fn legacy_admin_mutation(payload: &AdminPayload) -> bool {
    matches!(
        payload,
        AdminPayload::CreateBackup
            | AdminPayload::AddUser { .. }
            | AdminPayload::DeleteCamera { .. }
            | AdminPayload::SetCameraManualArchive { .. }
            | AdminPayload::ToggleRecordingRule { .. }
            | AdminPayload::DeleteRecordingRule { .. }
            | AdminPayload::CycleRecordingDefaultRetention { .. }
            | AdminPayload::CycleRecordingStorageQuota { .. }
            | AdminPayload::SetUiBackgroundCamera { .. }
            | AdminPayload::CycleUiBackgroundInterval
            | AdminPayload::SetUiBackgroundRtspFallback { .. }
            | AdminPayload::CycleUserRole { .. }
            | AdminPayload::CycleUserLanguage { .. }
            | AdminPayload::ResetUserAccess { .. }
            | AdminPayload::ToggleUserRoomAccess { .. }
            | AdminPayload::ToggleUserDeviceAccess { .. }
            | AdminPayload::InheritUserDeviceAccess { .. }
            | AdminPayload::ToggleUserDeviceNotify { .. }
            | AdminPayload::DeleteUser { .. }
            | AdminPayload::ToggleRecordingRuleDetail { .. }
            | AdminPayload::ToggleRecordingRuleNotify { .. }
            | AdminPayload::DuplicateRecordingRule { .. }
            | AdminPayload::TestRecordingRule { .. }
            | AdminPayload::ToggleRecordingRuleNoise { .. }
            | AdminPayload::CheckCameraHealth { .. }
            | AdminPayload::ToggleRecordingRuleGroup { .. }
            | AdminPayload::ToggleRecordingRuleGroupForRoom { .. }
            | AdminPayload::ToggleRecordingRuleGroupDetail { .. }
            | AdminPayload::ToggleRecordingRuleGroupDetailForRoom { .. }
            | AdminPayload::DeleteRecordingRuleGroup { .. }
            | AdminPayload::DeleteRecordingRuleGroupForRoom { .. }
            | AdminPayload::CycleRecordingRuleGroupAccess { .. }
            | AdminPayload::CycleRecordingRuleGroupAccessForRoom { .. }
            | AdminPayload::ToggleRecordingRuleGroupRule { .. }
            | AdminPayload::ToggleRecordingRuleGroupRuleForRoom { .. }
            | AdminPayload::ToggleRuleGroupItem { .. }
            | AdminPayload::EnsureDefaultRuleGroups
            | AdminPayload::EnsureDefaultRuleGroupsForRoom { .. }
            | AdminPayload::EnsureDefaultRuleGroupsForWizard
            | AdminPayload::EnsureDefaultRuleGroupsForEdit { .. }
            | AdminPayload::ToggleUserVoice { .. }
            | AdminPayload::CycleUserVoiceEngine { .. }
            | AdminPayload::StartRecordingRuleWizard { .. }
            | AdminPayload::WizardPickCamera { .. }
            | AdminPayload::WizardPickEntity { .. }
            | AdminPayload::WizardPickMode { .. }
            | AdminPayload::WizardPickTail { .. }
            | AdminPayload::WizardPickRetention { .. }
            | AdminPayload::WizardPickGroup { .. }
            | AdminPayload::WizardCreateRule { .. }
            | AdminPayload::WizardPickConditionEntity { .. }
            | AdminPayload::WizardPickConditionOperator { .. }
            | AdminPayload::WizardRemoveCondition { .. }
            | AdminPayload::WizardToggleLogic
            | AdminPayload::WizardPickWizardTail { .. }
            | AdminPayload::WizardPickWizardRetention { .. }
            | AdminPayload::WizardPickActiveTimePreset { .. }
            | AdminPayload::WizardToggleGroup { .. }
            | AdminPayload::WizardCreateCurrentRule
            | AdminPayload::SetRecordingRuleActiveTimePreset { .. }
            | AdminPayload::ToggleRecordingRuleActiveDay { .. }
            | AdminPayload::CycleRecordingRuleLogic { .. }
            | AdminPayload::DeleteRecordingRuleCondition { .. }
            | AdminPayload::WizardCancel
            | AdminPayload::ToggleRecordingRuleEditGroupItem { .. }
            | AdminPayload::DeleteActionGroup { .. }
            | AdminPayload::ToggleActionGroupItem { .. }
            | AdminPayload::ToggleActionGroupAccess { .. }
            | AdminPayload::ToggleActionGroupEnabled { .. }
            | AdminPayload::ExecuteActionGroup { .. }
            | AdminPayload::ToggleHaNativeActionAccess { .. }
            | AdminPayload::ToggleHaNativeActionEnabled { .. }
            | AdminPayload::ResetHaNativeActionAlias { .. }
            | AdminPayload::ExecuteHaNativeAction { .. }
            | AdminPayload::ToggleActionScheduleDay { .. }
            | AdminPayload::CycleActionScheduleCommand { .. }
            | AdminPayload::ToggleActionScheduleEnabled { .. }
            | AdminPayload::DeleteActionSchedule { .. }
            | AdminPayload::ToggleRecordingRulePreRoll { .. }
            | AdminPayload::ToggleUserQuietHours { .. }
            | AdminPayload::WizardNew { .. }
            | AdminPayload::WizardToggleActiveDay { .. }
            | AdminPayload::WizardTogglePreRoll
    )
}

impl Payload {
    /// Persisted contexts from older versions can contain action callbacks.
    /// Refreshing them must only read state, including after a restart.
    pub fn for_refresh(&self) -> Self {
        match self {
            Self::Admin(AdminPayload::SetCameraManualArchive { room, camera, .. }) => {
                Self::Admin(AdminPayload::RoomCameraDetail {
                    room: *room,
                    camera: *camera,
                })
            }
            Self::Admin(AdminPayload::WizardDraft { id, .. }) => {
                Self::Admin(AdminPayload::WizardResume { id: *id })
            }
            Self::Admin(
                AdminPayload::WizardCreateCurrentRule
                | AdminPayload::WizardCancel
                | AdminPayload::WizardToggleLogic
                | AdminPayload::WizardToggleGroup { .. }
                | AdminPayload::WizardRemoveCondition { .. },
            ) => Self::Admin(AdminPayload::WizardConfirmGroups),
            Self::Control(control) => Self::Control(control_recovery_payload(control)),
            Self::Personal(p) => Self::Personal(p.for_refresh()),
            Self::Schedule(p) => p.for_refresh(),
            Self::Admin(AdminPayload::PromptCreateActionScheduleTime { target, .. }) => {
                Self::Admin(AdminPayload::ActionSchedules { target: *target })
            }
            Self::Admin(
                AdminPayload::PromptEditActionScheduleTime { target, schedule }
                | AdminPayload::ToggleActionScheduleDay {
                    target, schedule, ..
                }
                | AdminPayload::CycleActionScheduleCommand { target, schedule }
                | AdminPayload::ToggleActionScheduleEnabled { target, schedule }
                | AdminPayload::DeleteActionSchedule { target, schedule },
            ) => Self::Admin(AdminPayload::ActionScheduleDetail {
                target: *target,
                schedule: *schedule,
            }),
            Self::Admin(AdminPayload::ExecuteActionGroup { group, .. }) => {
                Self::Admin(AdminPayload::ActionGroupDetail { group: *group })
            }
            Self::Admin(AdminPayload::ExecuteHaNativeAction { action }) => {
                Self::Admin(AdminPayload::HaNativeActionDetail { action: *action })
            }
            Self::Camera(
                CameraPayload::StopRecording { camera, session }
                | CameraPayload::ToggleRecordingPin { camera, session }
                | CameraPayload::DeleteRecording { camera, session },
            ) => Self::Camera(CameraPayload::RecordingSession {
                camera: *camera,
                session: *session,
            }),
            Self::Camera(CameraPayload::ToggleRecordingGroupMode { group }) => {
                Self::Camera(CameraPayload::RecordingGroupModeDetail { group: *group })
            }
            Self::Command(
                CommandPayload::Confirm { id }
                | CommandPayload::ConfirmReviewed { id, .. }
                | CommandPayload::Cancel { id }
                | CommandPayload::Result { id },
            ) => Self::Command(CommandPayload::Result { id: *id }),
            Self::Command(
                CommandPayload::Choose { id, .. } | CommandPayload::CancelChoice { id },
            ) => Self::Command(CommandPayload::Choice { id: *id, page: 0 }),
            Self::Admin(admin) if legacy_admin_mutation(admin) => {
                Self::Admin(AdminPayload::ListActions)
            }
            Self::Settings(settings) => Self::Settings(settings.for_refresh()),
            Self::AdminSettings(settings) => Self::AdminSettings(settings.for_refresh()),
            Self::Camera(CameraPayload::Snapshot { id } | CameraPayload::Clip { id, .. }) => {
                Self::Camera(CameraPayload::CameraDetail { id: *id })
            }
            Self::Camera(
                CameraPayload::SendRecordingSegment {
                    camera, session, ..
                }
                | CameraPayload::SendRecordingAll { camera, session },
            ) => Self::Camera(CameraPayload::RecordingSession {
                camera: *camera,
                session: *session,
            }),
            _ => self.clone(),
        }
    }

    pub fn temperature_command(
        &self,
    ) -> Option<(i64, i64, crate::core::climate_control::TemperatureCommand)> {
        use crate::core::climate_control::TemperatureCommand;
        match self {
            Self::Control(ControlPayload::QuickAction {
                room,
                device,
                cmd: DeviceCmd::SetTemp(target),
            }) => Some((*room, *device, TemperatureCommand::Set(*target))),
            Self::Control(ControlPayload::QuickAction {
                room,
                device,
                cmd: DeviceCmd::AdjustTemp(direction),
            }) => Some((*room, *device, TemperatureCommand::Step(*direction))),
            _ => None,
        }
    }

    pub fn is_navigation_view(&self) -> bool {
        matches!(
            self,
            Self::Home
                | Self::Help
                | Self::DeviceDetails { .. }
                | Self::GroupDevices { .. }
                | Self::Personal(
                    super::personal::PersonalPayload::Settings
                        | super::personal::PersonalPayload::Notifications { .. }
                        | super::personal::PersonalPayload::Subscription { .. }
                        | super::personal::PersonalPayload::Favorites { .. }
                        | super::personal::PersonalPayload::FavoriteOptions { .. }
                )
                | Self::Control(
                    ControlPayload::ListRooms
                        | ControlPayload::ActionGroupsPage { .. }
                        | ControlPayload::RoomDetail { .. }
                        | ControlPayload::RoomsPage { .. }
                        | ControlPayload::RoomPage { .. }
                        | ControlPayload::ActionGroups
                        | ControlPayload::ActionGroupDetail { .. }
                        | ControlPayload::HaNativeActionDetail { .. }
                )
                | Self::Camera(
                    CameraPayload::ListCameras
                        | CameraPayload::ListCamerasPage { .. }
                        | CameraPayload::RecordingGroupModesPage { .. }
                        | CameraPayload::CameraDetail { .. }
                        | CameraPayload::RecordingArchive { .. }
                        | CameraPayload::RecordingArchiveFiltered { .. }
                        | CameraPayload::RecordingArchiveFilters { .. }
                        | CameraPayload::RecordingArchiveRules { .. }
                        | CameraPayload::RecordingArchiveRule { .. }
                        | CameraPayload::CameraDetails { .. }
                        | CameraPayload::RecordingArchivePage { .. }
                        | CameraPayload::RecordingSession { .. }
                )
        )
    }

    pub fn is_device_view(&self) -> bool {
        matches!(self, Self::Control(ControlPayload::DeviceControl { .. }))
    }

    pub fn is_chart_navigation(&self) -> bool {
        matches!(
            self,
            Self::Control(ControlPayload::QuickAction {
                cmd: DeviceCmd::ShowChart { .. }
                    | DeviceCmd::ShowChartRange { .. }
                    | DeviceCmd::OpenChartRange
                    | DeviceCmd::EditChartRange { .. },
                ..
            })
        )
    }

    /// Сериализация в компактную Base64 строку.
    /// JSON (67 байт) -> Binary (~12 байт) -> Base64 (~16 символов).
    #[allow(clippy::inherent_to_string)]
    pub fn to_string(&self) -> String {
        match postcard::to_allocvec(self) {
            Ok(bin) => B64.encode(bin),
            Err(e) => {
                log::error!("Serialization failed: {}", e);
                String::new()
            }
        }
    }

    pub fn from_string(s: &str) -> Result<Self, anyhow::Error> {
        let bin = B64
            .decode(s)
            .map_err(|e| anyhow::anyhow!("Base64 decode failed for '{}': {}", s, e))?;

        postcard::from_bytes(&bin).map_err(|e| {
            // Google Standard: Детальный лог ошибки десериализации
            anyhow::anyhow!("Binary decode failed. Bytes: {:?}, Error: {}", bin, e)
        })
    }
}

pub async fn router(
    payload: Payload,
    user_id: u64,
    config: Arc<AppConfig>,
) -> anyhow::Result<View> {
    if user_id == config.root_user {
        db::add_user(user_id, &config.db).await?;
    }
    let generation = db::user::admission_generation(user_id, &config.db)
        .await?
        .context("User admission revoked")?;
    if let Payload::TextPage { screen, page } = payload {
        let mut view = super::text_pages::render(screen, page, user_id, config).await?;
        view.admission_generation = Some(generation);
        return Ok(view);
    }
    let notifications = config.get_header_data(user_id).await;
    // let notifications = super::view::format_header(header_data);
    let is_admin = config.root_user == user_id;
    let lang = db::get_user_language(user_id, &config.db)
        .await
        .ok()
        .flatten()
        .unwrap_or(config.default_language);

    debug!(
        "ROUTER CALL: user_id={}, payload {}",
        user_id,
        payload.to_string()
    );

    let displayed_resources = Default::default();
    let ctx = RenderContext {
        displayed_resources,
        user_id,
        admission_generation: generation.clone(),
        config: config.clone(),
        notifications,
        is_admin,
        lang,
        settings_origin: SettingsOrigin::Home,
    };
    let displayed_resources = ctx.displayed_resources.clone();

    if let Payload::Control(ControlPayload::QuickAction { room, device, cmd }) = &payload {
        if !can_run_device_action(&ctx, *device, cmd).await? {
            return Ok(access_denied_view(
                ctx,
                Payload::Control(ControlPayload::RoomDetail { room: *room }),
            ));
        }
    }
    let compact = matches!(payload, Payload::Home | Payload::Control(_));
    let mut view = match super::confirmations::intercept(&ctx, &payload).await {
        Ok(Some(view)) => view,
        Err(error) => {
            log::warn!("UI confirmation preparation failed for user {user_id}: {error:#}");
            control_error_view(
                ctx,
                match &payload {
                    Payload::Control(control) => control_recovery_payload(control),
                    _ => ControlPayload::ActionGroups,
                },
                true,
            )
        }
        Ok(None) => match payload {
            Payload::TextPage { .. } => unreachable!("handled before routing"),
            Payload::Home => super::screens::home::render(ctx).await?,
            Payload::Help => super::help::render(ctx, None).await?,
            Payload::HelpTopic(topic) => super::help::render(ctx, Some(topic)).await?,
            Payload::Schedule(p) => super::schedule_drafts::route(ctx, p).await?,
            Payload::GroupDevices { group, page } => {
                super::screens::action_groups::render_group_devices(ctx, group, page).await?
            }
            Payload::Personal(p) => super::personal::render(ctx, p).await?,
            Payload::TemperatureInput { room, device } => {
                super::personal::temperature_input(ctx, room, device).await?
            }
            Payload::DeviceDetails { room, device } => {
                super::personal::device_details(ctx, room, device).await?
            }
            Payload::Control(sub_payload) => router_control(ctx, sub_payload).await?,
            Payload::Settings(sub_payload) => router_settings(ctx, sub_payload).await?,
            Payload::Camera(sub_payload) => router_camera(ctx, sub_payload).await?,
            Payload::Command(CommandPayload::Choice { id, page }) => {
                super::command_choices::render(&ctx, id, page).await?
            }
            Payload::Command(
                CommandPayload::Choose { id, .. } | CommandPayload::CancelChoice { id },
            ) => super::command_choices::render(&ctx, id, 0).await?,
            Payload::Command(
                CommandPayload::Result { id }
                | CommandPayload::Confirm { id }
                | CommandPayload::ConfirmReviewed { id, .. }
                | CommandPayload::Cancel { id },
            ) => super::command_choices::result(&ctx, id).await?,
            Payload::Admin(sub_payload) => router_admin(ctx, sub_payload).await?,
            Payload::InDev => super::screens::common::in_dev_menu(ctx, Payload::Home).await?,
            Payload::AdminSettings(sub_payload) => {
                let mut ctx = ctx;
                ctx.settings_origin = SettingsOrigin::Admin;
                router_settings(ctx, sub_payload).await?
            }
        },
    };
    view.displayed_resources.extend(
        displayed_resources
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned(),
    );
    view.admission_generation = Some(generation);
    view.compact |= compact;
    let final_lang = db::get_user_language(user_id, &config.db)
        .await
        .ok()
        .flatten()
        .unwrap_or(config.default_language);
    if matches!(
        &view.payload,
        Payload::Camera(_)
            | Payload::Control(
                ControlPayload::ActionGroups
                    | ControlPayload::ActionGroupDetail { .. }
                    | ControlPayload::HaNativeActionDetail { .. }
            )
    ) {
        let refresh = view.payload.for_refresh().to_string();
        if !view.kb.inline_keyboard.iter().flatten().any(|button| {
            matches!(&button.kind,
            teloxide::types::InlineKeyboardButtonKind::CallbackData(data) if data == &refresh)
        }) {
            let position = view.kb.inline_keyboard.len().saturating_sub(1);
            view.kb.inline_keyboard.insert(
                position,
                vec![teloxide::types::InlineKeyboardButton::callback(
                    t(final_lang, "control.refresh"),
                    refresh,
                )],
            );
        }
        let home = Payload::Home.to_string();
        if !view.kb.inline_keyboard.iter().flatten().any(|button| {
            matches!(&button.kind,
            teloxide::types::InlineKeyboardButtonKind::CallbackData(data) if data == &home)
        }) {
            view.kb
                .inline_keyboard
                .push(vec![super::screens::common::main_menu_button_lang(
                    final_lang,
                )]);
        }
    }
    let favorite = match &view.payload {
        Payload::Control(ControlPayload::DeviceControl { room, device })
        | Payload::DeviceDetails { room, device } => {
            Some(super::personal::FavoriteAction::Device {
                room: *room,
                device: *device,
            })
        }
        Payload::Control(ControlPayload::QuickAction {
            room,
            device,
            cmd: DeviceCmd::ShowChart { .. } | DeviceCmd::ShowChartRange { .. },
        }) => Some(super::personal::FavoriteAction::Device {
            room: *room,
            device: *device,
        }),
        Payload::Camera(CameraPayload::CameraDetail { id }) => {
            Some(super::personal::FavoriteAction::Camera { id: *id })
        }
        Payload::Control(ControlPayload::ActionGroupDetail { group }) => {
            Some(super::personal::FavoriteAction::GroupOn { id: *group })
        }
        Payload::Control(ControlPayload::HaNativeActionDetail { action }) => {
            Some(super::personal::FavoriteAction::Native { id: *action })
        }
        _ => None,
    };
    if let Some(target) = favorite {
        let mut row = vec![teloxide::types::InlineKeyboardButton::callback(
            super::personal::words(final_lang, "☆ В избранное", "☆ Add favorite"),
            Payload::Personal(super::personal::PersonalPayload::FavoriteOptions {
                target: target.clone(),
            })
            .to_string(),
        )];
        if let super::personal::FavoriteAction::Device { device, .. } = target {
            if let Some(dev) = db::devices::get_device_by_id(device, &config.db).await? {
                let subscribed =
                    db::subscriptions::is_subscribed(user_id as i64, &dev.entity_id, &config.db)
                        .await?;
                let can_notify = db::access::can_notify_entity_for_device_id(
                    user_id, is_admin, device, &config.db,
                )
                .await?;
                if subscribed || can_notify {
                    row.push(teloxide::types::InlineKeyboardButton::callback(
                        if subscribed {
                            super::personal::words(
                                final_lang,
                                "Выключить уведомления",
                                "Disable notifications",
                            )
                        } else {
                            super::personal::words(
                                final_lang,
                                "Включить уведомления",
                                "Enable notifications",
                            )
                        },
                        Payload::Personal(super::personal::PersonalPayload::SetSubscription {
                            device,
                            enabled: !subscribed,
                        })
                        .to_string(),
                    ));
                } else {
                    row.push(teloxide::types::InlineKeyboardButton::callback(
                        super::personal::words(
                            final_lang,
                            "Уведомления запрещены",
                            "Notifications disabled",
                        ),
                        Payload::Personal(super::personal::PersonalPayload::Subscription {
                            device,
                        })
                        .to_string(),
                    ));
                }
            }
        }
        // Cancel can restore a fully decorated cached graph view.
        view.kb
            .inline_keyboard
            .retain(|old| !old.iter().any(|b| b.kind == row[0].kind));
        let index = view.kb.inline_keyboard.len().saturating_sub(1);
        view.kb.inline_keyboard.insert(index, row);
    }
    view.lang = final_lang;
    super::screen_structure::apply(&mut view);
    view.rendered_at = Some(chrono::Utc::now());
    super::text_pages::prepare(&mut view, user_id, &config).await?;
    Ok(view)
}

async fn router_control(ctx: RenderContext, payload: ControlPayload) -> anyhow::Result<View> {
    let action_failed = matches!(&payload, ControlPayload::QuickAction { cmd, .. } if action_requires_control(cmd))
        || matches!(
            &payload,
            ControlPayload::ExecuteActionGroup { .. }
                | ControlPayload::ExecuteHaNativeAction { .. }
        );
    let recovery = control_recovery_payload(&payload);
    match router_control_inner(ctx.clone(), payload).await {
        Ok(view) => Ok(view),
        Err(error) => {
            log::warn!(
                "Control screen failed for user {}: {:#}",
                ctx.user_id,
                error
            );
            let lang = ctx.lang;
            let mut view = control_error_view(ctx, recovery, action_failed);
            if error.is::<crate::core::devices::CriticalConsentRequired>() {
                view.alert = Some(
                    super::personal::words(
                        lang,
                        "Команда не отправлена: устройство стало критическим. Откройте действие заново и подтвердите его.",
                        "Command not sent: the device became critical. Reopen the action and confirm it.",
                    )
                    .into(),
                );
            }
            Ok(view)
        }
    }
}

fn control_recovery_payload(payload: &ControlPayload) -> ControlPayload {
    match payload {
        ControlPayload::QuickAction {
            room,
            device,
            cmd: DeviceCmd::EditChartRange { draft, .. },
        } => ControlPayload::QuickAction {
            room: *room,
            device: *device,
            cmd: DeviceCmd::EditChartRange {
                draft: *draft,
                edit: ChartRangeEdit::Read,
            },
        },
        ControlPayload::ConfirmAction { id } | ControlPayload::CancelAction { id } => {
            ControlPayload::ReviewAction { id: *id }
        }
        ControlPayload::QuickAction {
            cmd:
                DeviceCmd::ShowChart { .. }
                | DeviceCmd::ShowChartRange { .. }
                | DeviceCmd::EditTemperature
                | DeviceCmd::EnterManualInput,
            ..
        } => payload.clone(),
        ControlPayload::QuickAction { room, device, cmd } => match cmd {
            DeviceCmd::SetTemp(_) => ControlPayload::DeviceControl {
                room: *room,
                device: *device,
            },
            DeviceCmd::Toggle | DeviceCmd::TurnOn | DeviceCmd::TurnOff | DeviceCmd::SetLevel(_) => {
                ControlPayload::RoomDetail { room: *room }
            }
            _ => ControlPayload::DeviceControl {
                room: *room,
                device: *device,
            },
        },
        ControlPayload::ExecuteActionGroup { group, .. } => {
            ControlPayload::ActionGroupDetail { group: *group }
        }
        ControlPayload::ExecuteHaNativeAction { action } => {
            ControlPayload::HaNativeActionDetail { action: *action }
        }
        _ => payload.clone(),
    }
}

fn control_error_view(ctx: RenderContext, recovery: ControlPayload, action_failed: bool) -> View {
    let back = match &recovery {
        ControlPayload::DeviceControl { room, .. } => {
            Payload::Control(ControlPayload::RoomDetail { room: *room })
        }
        ControlPayload::QuickAction { room, .. } => {
            Payload::Control(ControlPayload::RoomDetail { room: *room })
        }
        ControlPayload::RoomDetail { .. } | ControlPayload::RoomPage { .. } => {
            Payload::Control(ControlPayload::ListRooms)
        }
        ControlPayload::ActionGroupDetail { .. } | ControlPayload::HaNativeActionDetail { .. } => {
            Payload::Control(ControlPayload::ActionGroups)
        }
        _ => Payload::Home,
    };
    let payload = Payload::Control(recovery);
    View {
        notifications: ctx.notifications,
        alert: Some(
            t(
                ctx.lang,
                if action_failed {
                    "control.action_failed"
                } else {
                    "control.load_failed"
                },
            )
            .into(),
        ),
        kb: InlineKeyboardMarkup::new(vec![
            vec![teloxide::types::InlineKeyboardButton::callback(
                t(ctx.lang, "control.refresh"),
                payload.to_string(),
            )],
            vec![super::screens::common::back_button_lang(ctx.lang, back)],
            vec![super::screens::common::main_menu_button_lang(ctx.lang)],
        ]),
        payload,
        lang: ctx.lang,
        ..Default::default()
    }
}

async fn router_control_inner(ctx: RenderContext, payload: ControlPayload) -> anyhow::Result<View> {
    match payload {
        ControlPayload::ReviewAction { id } => {
            super::confirmations::handle(&ctx, id, false, false).await
        }
        ControlPayload::ConfirmAction { id } => {
            super::confirmations::handle(&ctx, id, true, false).await
        }
        ControlPayload::CancelAction { id } => {
            super::confirmations::handle(&ctx, id, false, true).await
        }
        ControlPayload::RoomsPage { page } => {
            super::screens::rooms::render_page(ctx, RoomViewMode::Control, Some(page)).await
        }
        ControlPayload::RoomPage { room, page } => {
            if !db::rooms::can_open_room(ctx.user_id, ctx.is_admin, room, &ctx.config.db).await? {
                return Ok(access_denied_view(
                    ctx,
                    Payload::Control(ControlPayload::ListRooms),
                ));
            }
            room::render_page(ctx, room, RoomViewMode::Control, Some(page)).await
        }
        ControlPayload::ListRooms => {
            Ok(super::screens::rooms::render(ctx, RoomViewMode::Control).await?)
        }
        ControlPayload::ActionGroupsPage { page } => {
            super::screens::action_groups::render_user_list_page(ctx, Some(page)).await
        }
        ControlPayload::ActionGroups => {
            Ok(super::screens::action_groups::render_user_list(ctx).await?)
        }
        ControlPayload::ActionGroupDetail { group } => {
            Ok(super::screens::action_groups::render_group_detail(ctx, group, false).await?)
        }
        ControlPayload::ExecuteActionGroup { group, command } => {
            let result = crate::core::action_groups::execute_action_group(
                group,
                command,
                crate::core::action_groups::ActionActor::User(ctx.user_id),
                ctx.config.clone(),
            )
            .await;
            let mut view =
                super::screens::action_groups::render_group_detail(ctx, group, false).await?;
            match result {
                Ok(result) if result.status() == "ok" => view.notice = Some(result.user_message()),
                Ok(result) => view.alert = Some(result.user_message()),
                Err(error) => view.alert = Some(error.to_string()),
            }
            Ok(view)
        }
        ControlPayload::HaNativeActionDetail { action } => {
            Ok(super::screens::action_groups::render_ha_native_detail(ctx, action, false).await?)
        }
        ControlPayload::ExecuteHaNativeAction { action } => {
            let result = crate::core::action_groups::execute_ha_native_target(
                action,
                crate::core::action_groups::ActionActor::User(ctx.user_id),
                ctx.config.clone(),
            )
            .await;
            let mut view =
                super::screens::action_groups::render_ha_native_detail(ctx, action, false).await?;
            match result {
                Ok(result) if result.status() == "ok" => view.notice = Some(result.user_message()),
                Ok(result) => view.alert = Some(result.user_message()),
                Err(error) => view.alert = Some(error.to_string()),
            }
            Ok(view)
        }
        ControlPayload::RoomDetail { room } => {
            if !db::rooms::can_open_room(ctx.user_id, ctx.is_admin, room, &ctx.config.db).await? {
                return Ok(access_denied_view(
                    ctx,
                    Payload::Control(ControlPayload::ListRooms),
                ));
            }

            Ok(room::render(ctx, room, RoomViewMode::Control).await?)
        }
        ControlPayload::DeviceControl { room, device } => {
            if !db::access::can_view_device(ctx.user_id, ctx.is_admin, device, &ctx.config.db)
                .await?
            {
                return Ok(access_denied_view(
                    ctx,
                    Payload::Control(ControlPayload::RoomDetail { room }),
                ));
            }
            let saved = super::screens::control::sensor_view::saved_chart_payload(
                ctx.user_id,
                room,
                device,
                &ctx.config,
            )
            .await?;
            let cmd = match saved {
                Payload::Control(ControlPayload::QuickAction { cmd, .. }) => cmd,
                _ => DeviceCmd::ShowChart { h: 24, o: 0 },
            };
            super::screens::control::device_control::render(ctx, room, device, cmd).await
        }
        ControlPayload::QuickAction { room, device, cmd } => {
            if !can_run_device_action(&ctx, device, &cmd).await? {
                return Ok(access_denied_view(
                    ctx,
                    Payload::Control(ControlPayload::RoomDetail { room }),
                ));
            }

            if matches!(cmd, DeviceCmd::EditTemperature) {
                return super::screens::control::device_control::render(
                    ctx,
                    room,
                    device,
                    DeviceCmd::ShowChart { h: 24, o: 0 },
                )
                .await;
            }
            if matches!(
                cmd,
                DeviceCmd::OpenChartRange | DeviceCmd::EditChartRange { .. }
            ) {
                return super::html_ui::range::render(ctx, room, device, cmd).await;
            }
            if matches!(
                cmd,
                DeviceCmd::ShowChart { .. } | DeviceCmd::ShowChartRange { .. }
            ) {
                return super::screens::control::device_control::render(ctx, room, device, cmd)
                    .await;
            }

            if let Some((_, _, command)) = Payload::Control(ControlPayload::QuickAction {
                room,
                device,
                cmd: cmd.clone(),
            })
            .temperature_command()
            {
                let result = ctx
                    .config
                    .climate_controls
                    .enqueue(ctx.config.clone(), ctx.user_id, device, command)
                    .await?
                    .await
                    .context("Climate command worker stopped")??;
                let lang = ctx.lang;
                let mut view = super::screens::control::device_control::render(
                    ctx,
                    room,
                    device,
                    DeviceCmd::ShowChart { h: 24, o: 0 },
                )
                .await?;
                view.notice = Some(super::screens::control::temperature_command_notice(
                    lang, &result,
                ));
                return Ok(view);
            }

            let action = devices::DeviceAction::from(cmd.clone());

            let result = devices::handle_device_interaction(
                &ctx.config,
                ctx.user_id,
                &ctx.admission_generation,
                device,
                action,
                None,
            )
            .await?;

            match result {
                InteractionResult::Processed => {
                    let lang = ctx.lang;
                    let mut view = room::render(ctx, room, RoomViewMode::Control).await?;
                    view.notice = Some(t(lang, "control.sent").into());
                    Ok(view)
                }
                result @ (InteractionResult::ProcessedWithDetail
                | InteractionResult::RequiresDetail) => {
                    let lang = ctx.lang;
                    let mut view =
                        super::screens::control::device_control::render(ctx, room, device, cmd)
                            .await?;
                    if matches!(result, InteractionResult::ProcessedWithDetail) {
                        view.notice = Some(t(lang, "control.sent").into());
                    }
                    Ok(view)
                }
                InteractionResult::RequiresInput(intent) => {
                    let state = State::from_intent(intent, device, room);
                    let mut view = super::screens::control::sensor_view::render_manual_input(
                        room, device, state, ctx.lang,
                    );
                    let previous = super::screens::control::sensor_view::saved_chart_payload(
                        ctx.user_id,
                        room,
                        device,
                        &ctx.config,
                    )
                    .await?;
                    view.kb.inline_keyboard[0][0] = teloxide::types::InlineKeyboardButton::callback(
                        t(ctx.lang, "common.cancel"),
                        previous.to_string(),
                    );
                    Ok(view)
                }
                InteractionResult::Rejected { error } | InteractionResult::Error { error } => {
                    Err(anyhow::anyhow!(error))
                }
            }
        }
    }
}

async fn can_run_device_action(
    ctx: &RenderContext,
    device_id: i64,
    cmd: &DeviceCmd,
) -> anyhow::Result<bool> {
    if action_requires_control(cmd) {
        db::access::can_control_device(ctx.user_id, ctx.is_admin, device_id, &ctx.config.db).await
    } else {
        db::access::can_view_device(ctx.user_id, ctx.is_admin, device_id, &ctx.config.db).await
    }
}

async fn cycle_setting(
    key: &str,
    values: &[i64],
    default: i64,
    pool: &sqlx::SqlitePool,
) -> anyhow::Result<i64> {
    let current = db::settings::get_i64(key, pool).await?.unwrap_or(default);
    let next = values
        .iter()
        .position(|value| *value == current)
        .map(|index| values[(index + 1) % values.len()])
        .unwrap_or(default);
    db::settings::set_i64(key, next, pool).await?;
    Ok(next)
}

pub(super) fn action_requires_control(cmd: &DeviceCmd) -> bool {
    matches!(
        cmd,
        DeviceCmd::Toggle
            | DeviceCmd::TurnOn
            | DeviceCmd::TurnOff
            | DeviceCmd::SetLevel(_)
            | DeviceCmd::SetTemp(_)
            | DeviceCmd::AdjustTemp(_)
    )
}

fn access_denied_view(ctx: RenderContext, back_payload: Payload) -> View {
    View {
        admission_generation: Some(ctx.admission_generation),
        notifications: ctx.notifications,
        text: t(ctx.lang, "access.denied.text").to_string(),
        alert: Some(t(ctx.lang, "access.denied.alert").to_string()),
        kb: InlineKeyboardMarkup::new(vec![vec![crate::bot::screens::common::back_button_lang(
            ctx.lang,
            back_payload.clone(),
        )]]),
        payload: back_payload,
        ..Default::default()
    }
}

async fn router_camera(ctx: RenderContext, payload: CameraPayload) -> anyhow::Result<View> {
    match payload {
        CameraPayload::ListCameras => Ok(super::screens::cameras::render_list(ctx).await?),
        CameraPayload::ListCamerasPage { page } => {
            super::screens::cameras::render_list_page(ctx, Some(page)).await
        }
        CameraPayload::RecordingGroupModesPage { page } => {
            super::screens::cameras::render_recording_group_modes_page(ctx, Some(page)).await
        }
        CameraPayload::CameraDetail { id }
        | CameraPayload::Snapshot { id }
        | CameraPayload::Clip { id, .. } => {
            if !can_access_camera(&ctx, id).await? {
                return Ok(access_denied_view(
                    ctx,
                    Payload::Camera(CameraPayload::ListCameras),
                ));
            }

            Ok(super::screens::cameras::render_detail(ctx, id).await?)
        }
        CameraPayload::RecordingArchiveFilters { camera }
        | CameraPayload::RecordingArchiveRules { camera, .. }
        | CameraPayload::RecordingArchiveRule { camera, .. }
        | CameraPayload::CameraDetails { id: camera } => {
            if !can_access_camera(&ctx, camera).await? {
                return Ok(access_denied_view(
                    ctx,
                    Payload::Camera(CameraPayload::ListCameras),
                ));
            }
            match payload {
                CameraPayload::RecordingArchiveFilters { .. } => {
                    super::screens::cameras::render_recording_archive_filters(ctx, camera).await
                }
                CameraPayload::RecordingArchiveRules { page, .. } => {
                    super::screens::cameras::render_recording_archive_rules(ctx, camera, page).await
                }
                CameraPayload::RecordingArchiveRule { rule, page, .. } => {
                    super::screens::cameras::render_recording_archive_rule(ctx, camera, rule, page)
                        .await
                }
                _ => super::screens::cameras::render_details(ctx, camera).await,
            }
        }
        CameraPayload::RecordingArchive { camera } => {
            if !can_access_camera(&ctx, camera).await? {
                return Ok(access_denied_view(
                    ctx,
                    Payload::Camera(CameraPayload::ListCameras),
                ));
            }

            Ok(super::screens::cameras::render_recording_archive(ctx, camera).await?)
        }
        CameraPayload::RecordingArchivePage {
            camera,
            filter,
            page,
        } => {
            if !can_access_camera(&ctx, camera).await? {
                return Ok(access_denied_view(
                    ctx,
                    Payload::Camera(CameraPayload::ListCameras),
                ));
            }
            super::screens::cameras::render_recording_archive_page(ctx, camera, &filter, page).await
        }
        CameraPayload::RecordingArchiveFiltered { camera, filter } => {
            if !can_access_camera(&ctx, camera).await? {
                return Ok(access_denied_view(
                    ctx,
                    Payload::Camera(CameraPayload::ListCameras),
                ));
            }

            Ok(
                super::screens::cameras::render_recording_archive_filtered(ctx, camera, &filter)
                    .await?,
            )
        }
        CameraPayload::RecordingGroupModes => {
            Ok(super::screens::cameras::render_recording_group_modes(ctx).await?)
        }
        CameraPayload::RecordingGroupModeDetail { group } => {
            let can_toggle = db::camera_recording_rule_groups::can_user_toggle_group(
                ctx.user_id,
                ctx.config.root_user,
                group,
                &ctx.config.db,
            )
            .await?;
            if !can_toggle {
                return Ok(access_denied_view(
                    ctx,
                    Payload::Camera(CameraPayload::RecordingGroupModes),
                ));
            }
            Ok(super::screens::cameras::render_recording_group_mode_detail(ctx, group).await?)
        }
        CameraPayload::ToggleRecordingGroupMode { group } => {
            let can_toggle = db::camera_recording_rule_groups::can_user_toggle_group(
                ctx.user_id,
                ctx.config.root_user,
                group,
                &ctx.config.db,
            )
            .await?;
            if !can_toggle {
                return Ok(access_denied_view(
                    ctx,
                    Payload::Camera(CameraPayload::RecordingGroupModes),
                ));
            }
            let enabled = match db::camera_recording_rule_groups::toggle_group_enabled(
                group,
                ctx.user_id,
                ctx.config.root_user,
                &ctx.admission_generation,
                &ctx.config.db,
            )
            .await
            {
                Ok(enabled) => enabled,
                Err(error) => {
                    log::warn!("operation=recording_group_toggle owner={} object={} stage=commit result=denied reason={}", ctx.user_id, group, error);
                    return Ok(access_denied_view(
                        ctx,
                        Payload::Camera(CameraPayload::RecordingGroupModes),
                    ));
                }
            };
            log_rule_group_activity(
                &ctx,
                group,
                if enabled {
                    "rule_group.enable"
                } else {
                    "rule_group.pause"
                },
                Some("user mode toggle"),
            )
            .await;
            let lang = ctx.lang;
            let mut view =
                super::screens::cameras::render_recording_group_mode_detail(ctx, group).await?;
            view.notice = Some(recording_rule_group_toggle_notice(lang, enabled));
            Ok(view)
        }
        CameraPayload::RecordingSession { camera, session }
        | CameraPayload::SendRecordingSegment {
            camera, session, ..
        }
        | CameraPayload::SendRecordingAll { camera, session } => {
            if !can_access_camera(&ctx, camera).await? {
                return Ok(access_denied_view(
                    ctx,
                    Payload::Camera(CameraPayload::ListCameras),
                ));
            }
            if !recording_session_belongs_to_camera(session, camera, &ctx.config.db).await? {
                return Ok(access_denied_view(
                    ctx,
                    Payload::Camera(CameraPayload::RecordingArchive { camera }),
                ));
            }

            Ok(super::screens::cameras::render_recording_session(ctx, camera, session).await?)
        }
        CameraPayload::ConfirmDeleteRecording { camera, session } => {
            if !ctx.is_admin {
                return Ok(access_denied_view(
                    ctx,
                    Payload::Camera(CameraPayload::RecordingSession { camera, session }),
                ));
            }
            if !recording_session_belongs_to_camera(session, camera, &ctx.config.db).await? {
                return Ok(access_denied_view(
                    ctx,
                    Payload::Camera(CameraPayload::RecordingArchive { camera }),
                ));
            }

            let lang = ctx.lang;
            Ok(super::screens::admin::list_actions::render_confirm_action(
                ctx,
                t(lang, "camera.recording.delete.title"),
                t(lang, "camera.recording.delete.confirm"),
                Payload::Camera(CameraPayload::DeleteRecording { camera, session }),
                Payload::Camera(CameraPayload::RecordingSession { camera, session }),
            ))
        }
        CameraPayload::StopRecording { camera, session } => {
            if !ctx.is_admin
                || !can_access_camera(&ctx, camera).await?
                || !recording_session_belongs_to_camera(session, camera, &ctx.config.db).await?
            {
                return Ok(access_denied_view(
                    ctx,
                    Payload::Camera(CameraPayload::RecordingArchive { camera }),
                ));
            }

            db::camera_recording_sessions::request_stop(session, &ctx.config.db).await?;
            let lang = ctx.lang;
            let mut view =
                super::screens::cameras::render_recording_session(ctx, camera, session).await?;
            view.notice = Some(t(lang, "camera.recording.stop_notice").to_string());
            Ok(view)
        }
        CameraPayload::DeleteRecording { camera, session } => {
            if !ctx.is_admin {
                return Ok(access_denied_view(
                    ctx,
                    Payload::Camera(CameraPayload::RecordingSession { camera, session }),
                ));
            }

            let Some(recording_session) =
                db::camera_recording_sessions::get_session(session, &ctx.config.db).await?
            else {
                return Ok(access_denied_view(
                    ctx,
                    Payload::Camera(CameraPayload::RecordingArchive { camera }),
                ));
            };
            if recording_session.camera_id != camera {
                return Ok(access_denied_view(
                    ctx,
                    Payload::Camera(CameraPayload::RecordingArchive { camera }),
                ));
            }

            if matches!(recording_session.status.as_str(), "queued" | "recording") {
                let lang = ctx.lang;
                let mut view =
                    super::screens::cameras::render_recording_session(ctx, camera, session).await?;
                view.alert = Some(
                    super::personal::words(
                        lang,
                        "Сначала остановите запись и дождитесь завершения",
                        "Stop recording and wait for completion first",
                    )
                    .into(),
                );
                return Ok(view);
            }
            let deleted =
                crate::core::camera_recording::delete_recording_session_files(&ctx.config, session)
                    .await?;
            let lang = ctx.lang;
            let mut view = super::screens::cameras::render_recording_archive(ctx, camera).await?;
            view.notice = Some(if deleted {
                t(lang, "camera.recording.deleted_notice").to_string()
            } else {
                super::personal::words(lang, "Удаление запрошено", "Deletion requested").into()
            });
            Ok(view)
        }
        CameraPayload::ToggleRecordingPin { camera, session } => {
            if !ctx.is_admin
                || !can_access_camera(&ctx, camera).await?
                || !recording_session_belongs_to_camera(session, camera, &ctx.config.db).await?
            {
                return Ok(access_denied_view(
                    ctx,
                    Payload::Camera(CameraPayload::RecordingSession { camera, session }),
                ));
            }

            let pinned = db::camera_recording_sessions::toggle_pin(
                session,
                ctx.user_id as i64,
                &ctx.config.db,
            )
            .await?;
            let mut view =
                super::screens::cameras::render_recording_session(ctx, camera, session).await?;
            view.notice = Some(if pinned {
                "Запись закреплена".to_string()
            } else {
                "Запись откреплена".to_string()
            });
            Ok(view)
        }
    }
}

async fn can_access_camera(ctx: &RenderContext, camera_id: i64) -> anyhow::Result<bool> {
    Ok(
        db::cameras::get_accessible_camera(ctx.user_id, ctx.is_admin, camera_id, &ctx.config.db)
            .await?
            .is_some(),
    )
}

async fn router_settings(ctx: RenderContext, payload: SettingsPayload) -> anyhow::Result<View> {
    if !ctx.is_admin {
        return Ok(access_denied_view(ctx, Payload::Home));
    }

    let payload = match payload {
        SettingsPayload::StateAliasEditContext {
            room,
            device,
            context,
        }
        | SettingsPayload::StateAliasResetContext {
            room,
            device,
            context,
        } => {
            let Some(saved) =
                db::state_alias_contexts::load(context, ctx.user_id, device, &ctx.config.db)
                    .await?
            else {
                let back = ctx.settings_payload(SettingsPayload::StateAliases { room, device });
                let mut view = access_denied_view(ctx, back);
                view.alert = Some(
                    "Форма устарела. Откройте настройки состояния снова. / Reopen state settings."
                        .into(),
                );
                return Ok(view);
            };
            if matches!(payload, SettingsPayload::StateAliasEditContext { .. }) {
                SettingsPayload::EditStateAlias {
                    room,
                    device,
                    state: saved.state,
                }
            } else {
                SettingsPayload::ResetStateAlias {
                    room,
                    device,
                    state: saved.state,
                }
            }
        }
        other => other,
    };
    match payload {
        SettingsPayload::RoomsPage { page } => {
            super::screens::rooms::render_page(ctx, RoomViewMode::Settings, Some(page)).await
        }
        SettingsPayload::RoomPage { room, page } => {
            if !db::rooms::can_open_room(ctx.user_id, ctx.is_admin, room, &ctx.config.db).await? {
                let back = ctx.settings_payload(SettingsPayload::ListRooms);
                return Ok(access_denied_view(ctx, back));
            }
            room::render_page(ctx, room, RoomViewMode::Settings, Some(page)).await
        }
        SettingsPayload::ListRooms => {
            Ok(super::screens::rooms::render(ctx, RoomViewMode::Settings).await?)
        }
        SettingsPayload::RoomDetail { room } => {
            if !db::rooms::can_open_room(ctx.user_id, ctx.is_admin, room, &ctx.config.db).await? {
                let back = ctx.settings_payload(SettingsPayload::ListRooms);
                return Ok(access_denied_view(ctx, back));
            }

            Ok(room::render(ctx, room, RoomViewMode::Settings).await?)
        }
        SettingsPayload::DeviceDetail { room, device } => {
            if !db::access::can_view_device(ctx.user_id, ctx.is_admin, device, &ctx.config.db)
                .await?
            {
                let back = ctx.settings_payload(SettingsPayload::RoomDetail { room });
                return Ok(access_denied_view(ctx, back));
            }

            Ok(super::screens::settings::device_settings::render(ctx, room, device).await?)
        }
        SettingsPayload::EditName { room, device } => {
            let dev = db::devices::get_device_by_id(device, &ctx.config.db)
                .await?
                .context("Device not found")?;
            let active: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM devices WHERE id = ? AND archived = 0)",
            )
            .bind(device)
            .fetch_one(&ctx.config.db)
            .await?;
            if !active {
                return Ok(access_denied_view(ctx, Payload::Home));
            }
            let current = ctx.settings_payload(SettingsPayload::EditName { room, device });
            let back = ctx.settings_payload(SettingsPayload::DeviceDetail { room, device });
            let title = super::personal::words(ctx.lang, "Имя устройства", "Device name");
            let prompt = format!(
                "{}: {}\n{}",
                super::personal::words(ctx.lang, "Текущее имя", "Current name"),
                dev.alias.as_deref().unwrap_or(&dev.entity_id),
                super::personal::words(
                    ctx.lang,
                    "Введите имя: 1–128 символов, одна строка.",
                    "Enter a name: 1–128 characters, one line."
                )
            );
            let draft = db::ui_drafts::create(
                ctx.user_id,
                "device_name",
                &device.to_string(),
                ctx.config.session_ttl_hours,
                &ctx.config.db,
            )
            .await?;
            Ok(super::screens::admin::list_actions::render_user_input(
                ctx,
                State::WaitingForNameDraft {
                    device_id: device,
                    room_id: room,
                    draft_id: draft.id,
                },
                title,
                &prompt,
                current,
                back,
            ))
        }
        SettingsPayload::ToggleNotify { room, device } => {
            if !db::access::can_notify_entity_for_device_id(
                ctx.user_id,
                ctx.is_admin,
                device,
                &ctx.config.db,
            )
            .await?
            {
                let back = ctx.settings_payload(SettingsPayload::RoomDetail { room });
                return Ok(access_denied_view(ctx, back));
            }

            let dev = db::devices::get_device_by_id(device, &ctx.config.db)
                .await?
                .context("Device not found")?;
            db::subscriptions::toggle_subscription(
                ctx.user_id as i64,
                &dev.entity_id,
                &ctx.config.db,
            )
            .await?;
            super::screens::settings::device_settings::render(ctx, room, device).await
        }

        SettingsPayload::ToggleHide { room, device } => {
            if !ctx.is_admin {
                let back = ctx.settings_payload(SettingsPayload::RoomDetail { room });
                return Ok(access_denied_view(ctx, back));
            }

            let dev = db::devices::get_device_by_id(device, &ctx.config.db)
                .await?
                .context("Device not found")?;
            db::subscriptions::toggle_hidden(&dev.entity_id, &ctx.config.db).await?;
            super::screens::settings::device_settings::render(ctx, room, device).await
        }
        SettingsPayload::StateAliases { room, device } => {
            if !db::access::can_view_device(ctx.user_id, ctx.is_admin, device, &ctx.config.db)
                .await?
            {
                let back = ctx.settings_payload(SettingsPayload::RoomDetail { room });
                return Ok(access_denied_view(ctx, back));
            }

            super::screens::settings::device_settings::render_state_aliases(ctx, room, device).await
        }
        SettingsPayload::EditStateAlias {
            room,
            device,
            state,
        } => {
            if !ctx.is_admin {
                let back = ctx.settings_payload(SettingsPayload::RoomDetail { room });
                return Ok(access_denied_view(ctx, back));
            }

            let dev = db::devices::get_device_by_id(device, &ctx.config.db)
                .await?
                .context("Device not found")?;
            let current_alias =
                db::devices::get_state_alias(&dev.entity_id, &state, &ctx.config.db).await?;
            let context = db::state_alias_contexts::register(
                ctx.user_id,
                &db::state_alias_contexts::StateAliasContext {
                    device_id: device,
                    entity_id: dev.entity_id.clone(),
                    state: state.clone(),
                    admission_generation: ctx.admission_generation.clone(),
                },
                &ctx.config.db,
            )
            .await?;
            let current_payload = ctx.settings_payload(SettingsPayload::StateAliasEditContext {
                room,
                device,
                context,
            });
            let back_payload = ctx.settings_payload(SettingsPayload::StateAliases { room, device });
            Ok(super::screens::admin::list_actions::render_user_input(
                ctx,
                State::WaitingForStateAlias {
                    device_id: device,
                    original_state: state.clone(),
                    room_id: room,
                },
                "Алиас состояния",
                &format!(
                    "Введите новое имя для состояния `{}`.\nТекущий алиас: {}",
                    state,
                    current_alias.unwrap_or_else(|| "не задан".to_string())
                ),
                current_payload,
                back_payload,
            ))
        }
        SettingsPayload::ResetStateAlias {
            room,
            device,
            state,
        } => {
            if !ctx.is_admin {
                let back = ctx.settings_payload(SettingsPayload::RoomDetail { room });
                return Ok(access_denied_view(ctx, back));
            }

            let dev = db::devices::get_device_by_id(device, &ctx.config.db)
                .await?
                .context("Device not found")?;
            db::devices::delete_state_alias(&dev.entity_id, &state, &ctx.config.db).await?;
            ctx.config.remove_state_alias_cache(&dev.entity_id, &state);

            let mut view =
                super::screens::settings::device_settings::render_state_aliases(ctx, room, device)
                    .await?;
            view.notice = Some("Алиас состояния сброшен".to_string());
            Ok(view)
        }
        SettingsPayload::StateAliasEditContext { .. }
        | SettingsPayload::StateAliasResetContext { .. } => {
            unreachable!("state alias context resolved above")
        }
        SettingsPayload::ToggleStateInversion { room, device } => {
            if !ctx.is_admin {
                let back = ctx.settings_payload(SettingsPayload::RoomDetail { room });
                return Ok(access_denied_view(ctx, back));
            }

            let enabled = db::devices::toggle_state_inversion(device, &ctx.config.db).await?;
            let mut view =
                super::screens::settings::device_settings::render_state_aliases(ctx, room, device)
                    .await?;
            view.notice = Some(if enabled {
                "Логическая инверсия включена".to_string()
            } else {
                "Логическая инверсия выключена".to_string()
            });
            Ok(view)
        }
        SettingsPayload::ToggleCritical { room, device } => {
            if !ctx.is_admin {
                let back = ctx.settings_payload(SettingsPayload::RoomDetail { room });
                return Ok(access_denied_view(ctx, back));
            }

            let enabled = db::devices::toggle_device_critical(device, &ctx.config.db).await?;
            let mut view =
                super::screens::settings::device_settings::render(ctx, room, device).await?;
            view.notice = Some(if enabled {
                "Устройство помечено как критичное".to_string()
            } else {
                "Критичность устройства снята".to_string()
            });
            Ok(view)
        }
    }
}

async fn recording_session_belongs_to_camera(
    session_id: i64,
    camera_id: i64,
    pool: &sqlx::SqlitePool,
) -> anyhow::Result<bool> {
    Ok(db::camera_recording_sessions::get_session(session_id, pool)
        .await?
        .map(|session| session.camera_id == camera_id)
        .unwrap_or(false))
}

fn is_recording_wizard_payload(payload: &AdminPayload) -> bool {
    matches!(
        payload,
        AdminPayload::StartRecordingRuleWizard { .. }
            | AdminPayload::WizardPickCamera { .. }
            | AdminPayload::WizardSourcePage { .. }
            | AdminPayload::WizardPickEntity { .. }
            | AdminPayload::WizardPickMode { .. }
            | AdminPayload::WizardPickTail { .. }
            | AdminPayload::WizardPickRetention { .. }
            | AdminPayload::WizardPickGroup { .. }
            | AdminPayload::WizardAdvancedText { .. }
            | AdminPayload::WizardCreateRule { .. }
            | AdminPayload::WizardConditions
            | AdminPayload::WizardAddCondition
            | AdminPayload::WizardConditionEntityPage { .. }
            | AdminPayload::WizardPickConditionEntity { .. }
            | AdminPayload::WizardPickConditionOperator { .. }
            | AdminPayload::WizardRemoveCondition { .. }
            | AdminPayload::WizardToggleLogic
            | AdminPayload::WizardNextTail
            | AdminPayload::WizardPickWizardTail { .. }
            | AdminPayload::WizardPickWizardRetention { .. }
            | AdminPayload::WizardActiveTime
            | AdminPayload::WizardPickActiveTimePreset { .. }
            | AdminPayload::WizardPromptActiveTimeCustom
            | AdminPayload::WizardGroups
            | AdminPayload::EnsureDefaultRuleGroupsForWizard
            | AdminPayload::PromptCreateRecordingRuleGroupForWizard
            | AdminPayload::WizardCancel
            | AdminPayload::WizardToggleGroup { .. }
            | AdminPayload::WizardConfirmGroups
            | AdminPayload::WizardCreateCurrentRule
            | AdminPayload::WizardAdvancedCurrentText
            | AdminPayload::WizardDraft { .. }
            | AdminPayload::WizardResume { .. }
            | AdminPayload::WizardNew { .. }
            | AdminPayload::WizardActiveDays
            | AdminPayload::WizardToggleActiveDay { .. }
            | AdminPayload::WizardTogglePreRoll
    )
}

async fn router_admin(ctx: RenderContext, payload: AdminPayload) -> anyhow::Result<View> {
    use super::recording_rule_wizard::{persist_draft, restore_draft, RecordingRuleWizard};
    use super::screens::admin::list_actions::store_wizard;
    if !ctx.is_admin || !is_recording_wizard_payload(&payload) {
        if ctx.is_admin && matches!(payload, AdminPayload::PromptAddRecordingRule { .. }) {
            update_current_wizard(&ctx, |wizard| wizard.editing_text = false)?;
            persist_draft(&ctx.config, ctx.user_id).await?;
        }
        return router_admin_inner(ctx, payload).await;
    }
    let config = ctx.config.clone();
    let owner = ctx.user_id;
    let mut reading = false;
    let mut stale = false;
    let mut action = match payload {
        AdminPayload::WizardDraft {
            id,
            revision,
            action,
        } => {
            let Some(wizard) = restore_draft(&config, owner, Some(id)).await? else {
                let mut view = super::screens::admin::list_actions::render(ctx).await?;
                view.alert = Some("Черновик устарел или отменён. Откройте мастер заново.".into());
                return Ok(view);
            };
            if let Some(rule) = wizard.committed_rule_id {
                return super::screens::admin::list_actions::render_recording_rule_detail(
                    ctx,
                    wizard.room_id,
                    rule,
                )
                .await;
            }
            stale = wizard.revision != revision;
            let next = if stale {
                wizard_read_payload(&wizard)
            } else {
                *action
            };
            if !is_recording_wizard_payload(&next)
                || matches!(
                    next,
                    AdminPayload::WizardDraft { .. } | AdminPayload::WizardResume { .. }
                )
            {
                return Ok(access_denied_view(ctx, Payload::Home));
            }
            store_wizard(&ctx, wizard)?;
            reading = stale;
            next
        }
        AdminPayload::WizardResume { id } => {
            let Some(wizard) = restore_draft(&config, owner, Some(id)).await? else {
                let mut view = super::screens::admin::list_actions::render(ctx).await?;
                view.alert = Some("Черновик устарел или отменён. Откройте мастер заново.".into());
                return Ok(view);
            };
            if let Some(rule) = wizard.committed_rule_id {
                return super::screens::admin::list_actions::render_recording_rule_detail(
                    ctx,
                    wizard.room_id,
                    rule,
                )
                .await;
            }
            let next = wizard_read_payload(&wizard);
            store_wizard(&ctx, wizard)?;
            reading = true;
            next
        }
        AdminPayload::WizardNew { room } => {
            let mut wizard = RecordingRuleWizard::new(room);
            wizard.max_segment_seconds = Some(config.camera_recording_max_segment_seconds);
            wizard.pre_roll_enabled = Some(
                db::settings::get_i64(db::settings::CAMERA_PRE_ROLL_ENABLED, &config.db)
                    .await?
                    .unwrap_or(0)
                    != 0,
            );
            store_wizard(&ctx, wizard)?;
            AdminPayload::StartRecordingRuleWizard { room }
        }
        AdminPayload::WizardCreateCurrentRule => AdminPayload::WizardConfirmGroups,
        action => {
            if current_wizard(&ctx).is_none()
                || (matches!(action, AdminPayload::StartRecordingRuleWizard { .. })
                    && current_wizard(&ctx).is_some_and(|w| w.committed_rule_id.is_some()))
            {
                if let Some(wizard) = restore_draft(&config, owner, None).await? {
                    store_wizard(&ctx, wizard)?;
                } else if let Some(mut session) = config.sessions.get_mut(&owner) {
                    session.recording_rule_wizard = None;
                }
            }
            action
        }
    };
    if let AdminPayload::StartRecordingRuleWizard { room } = action {
        if current_wizard(&ctx).is_none() {
            let mut wizard = RecordingRuleWizard::new(room);
            wizard.max_segment_seconds = Some(config.camera_recording_max_segment_seconds);
            wizard.pre_roll_enabled = Some(
                db::settings::get_i64(db::settings::CAMERA_PRE_ROLL_ENABLED, &config.db)
                    .await?
                    .unwrap_or(0)
                    != 0,
            );
            let cameras = db::cameras::list_room_cameras(room, &config.db).await?;
            if cameras.len() == 1 {
                wizard.camera_id = Some(cameras[0].id);
                action = AdminPayload::WizardSourcePage { page: 0 };
            }
            store_wizard(&ctx, wizard)?;
        }
    }
    if !reading {
        match &action {
            AdminPayload::WizardPickCamera { room, camera } => {
                let valid = db::cameras::get_camera(*camera, &config.db)
                    .await?
                    .is_some_and(|c| c.room_id == Some(*room));
                if valid {
                    update_current_wizard(&ctx, |wizard| {
                        wizard.room_id = *room;
                        wizard.camera_id = Some(*camera);
                    })?;
                }
            }
            AdminPayload::WizardPickEntity {
                room,
                camera,
                device,
            } if db::devices::get_recording_wizard_candidate(*device, &config.db)
                .await?
                .is_some() =>
            {
                update_current_wizard(&ctx, |wizard| {
                    wizard.room_id = *room;
                    wizard.camera_id = Some(*camera);
                    wizard.reset_source(*device);
                })?;
            }
            AdminPayload::WizardPickMode { mode, .. } => {
                update_current_wizard(&ctx, |wizard| wizard.set_source_mode(*mode, None))?;
            }
            AdminPayload::WizardPickWizardTail { tail } => {
                update_current_wizard(&ctx, |wizard| wizard.tail_seconds = Some(*tail))?;
            }
            AdminPayload::WizardPickConditionEntity { device } => {
                update_current_wizard(&ctx, |wizard| {
                    if wizard
                        .pending_condition
                        .as_ref()
                        .is_none_or(|pending| pending.device_id != *device)
                    {
                        wizard.pending_condition =
                            Some(super::recording_rule_wizard::WizardPendingCondition {
                                device_id: *device,
                                operator: None,
                            });
                    }
                })?;
            }
            AdminPayload::WizardPickConditionOperator { operator } => {
                update_current_wizard(&ctx, |wizard| {
                    if let Some(pending) = wizard.pending_condition.as_mut() {
                        pending.operator = Some(*operator);
                    }
                })?;
            }
            _ => {}
        }
    }
    // Never replay a stored mutation when restoring an old session.
    let previous = current_wizard(&ctx);
    if !reading
        && matches!(action, AdminPayload::WizardGroups)
        && previous.as_ref().is_some_and(|w| {
            matches!(
                Payload::from_string(&w.step),
                Ok(Payload::Admin(AdminPayload::WizardConfirmGroups))
            )
        })
    {
        update_current_wizard(&ctx, |wizard| wizard.return_to_summary = true)?;
    }
    if !reading
        && matches!(
            action,
            AdminPayload::WizardPickActiveTimePreset { .. }
                | AdminPayload::WizardPickWizardRetention { .. }
        )
    {
        update_current_wizard(&ctx, |wizard| wizard.return_to_summary = false)?;
    }
    if !reading && matches!(action, AdminPayload::WizardAdvancedCurrentText) {
        update_current_wizard(&ctx, |wizard| wizard.editing_text = true)?;
    }
    let mut view = router_admin_inner(ctx, action).await?;
    if reading {
        if let (Some(wizard), Some(mut session)) = (previous, config.sessions.get_mut(&owner)) {
            session.recording_rule_wizard = Some(wizard);
        }
    } else if let Some(mut session) = config.sessions.get_mut(&owner) {
        if let Some(wizard) = session.recording_rule_wizard.as_mut() {
            if matches!(&view.payload,Payload::Admin(action) if is_recording_wizard_payload(action))
                && (!matches!(
                    view.payload,
                    Payload::Admin(AdminPayload::StartRecordingRuleWizard { .. })
                ) || wizard.step.is_empty())
            {
                wizard.step = view.payload.to_string();
            }
        }
    }
    if !reading {
        persist_draft(&config, owner).await?;
    }
    let wizard = config
        .sessions
        .get(&owner)
        .and_then(|s| s.recording_rule_wizard.clone());
    if let Some(wizard) = wizard {
        if let Some(id) = wizard.draft_id {
            for button in view.kb.inline_keyboard.iter_mut().flatten() {
                if let teloxide::types::InlineKeyboardButtonKind::CallbackData(data) =
                    &mut button.kind
                {
                    if let Ok(Payload::Admin(action)) = Payload::from_string(data) {
                        if is_recording_wizard_payload(&action)
                            && !matches!(
                                action,
                                AdminPayload::WizardResume { .. }
                                    | AdminPayload::WizardNew { .. }
                                    | AdminPayload::WizardDraft { .. }
                            )
                        {
                            *data = Payload::Admin(AdminPayload::WizardDraft {
                                id,
                                revision: wizard.revision,
                                action: Box::new(action),
                            })
                            .to_string();
                        }
                    }
                }
            }
            // The pinned exit is an action too: bind it to the same owner,
            // draft and revision as the visible keyboard before replacing the
            // current route with its read-only resume route.
            if let Some(Payload::Admin(action)) = &view.html_back {
                if is_recording_wizard_payload(action)
                    && !matches!(
                        action,
                        AdminPayload::WizardResume { .. }
                            | AdminPayload::WizardNew { .. }
                            | AdminPayload::WizardDraft { .. }
                    )
                {
                    view.html_back = Some(Payload::Admin(AdminPayload::WizardDraft {
                        id,
                        revision: wizard.revision,
                        action: Box::new(action.clone()),
                    }));
                }
            }
            if matches!(&view.payload,Payload::Admin(action) if is_recording_wizard_payload(action))
            {
                view.payload = Payload::Admin(AdminPayload::WizardResume { id });
            }
        }
    }
    if stale {
        view.alert = Some("Этот экран устарел. Показана актуальная версия черновика.".into());
    }
    Ok(view)
}

fn wizard_read_payload(wizard: &super::recording_rule_wizard::RecordingRuleWizard) -> AdminPayload {
    let payload = Payload::from_string(&wizard.step).ok();
    match payload {
        Some(Payload::Admin(
            AdminPayload::WizardPickActiveTimePreset { .. }
            | AdminPayload::WizardToggleGroup { .. },
        )) => AdminPayload::WizardGroups,
        Some(Payload::Admin(
            AdminPayload::WizardPickWizardRetention { .. }
            | AdminPayload::WizardPickRetention { .. }
            | AdminPayload::WizardPickGroup { .. }
            | AdminPayload::WizardAdvancedText { .. }
            | AdminPayload::WizardCreateRule { .. },
        )) => AdminPayload::WizardActiveTime,
        Some(Payload::Admin(
            AdminPayload::WizardCreateCurrentRule | AdminPayload::WizardConfirmGroups,
        )) => AdminPayload::WizardConfirmGroups,
        Some(Payload::Admin(action))
            if is_recording_wizard_payload(&action)
                && !matches!(
                    action,
                    AdminPayload::WizardDraft { .. }
                        | AdminPayload::WizardResume { .. }
                        | AdminPayload::WizardCancel
                        | AdminPayload::WizardNew { .. }
                        | AdminPayload::WizardToggleLogic
                        | AdminPayload::WizardRemoveCondition { .. }
                        | AdminPayload::EnsureDefaultRuleGroupsForWizard
                        | AdminPayload::WizardCreateRule { .. }
                ) =>
        {
            action
        }
        _ if wizard.camera_id.is_some() => AdminPayload::WizardSourcePage { page: 0 },
        _ => AdminPayload::StartRecordingRuleWizard {
            room: wizard.room_id,
        },
    }
}

async fn router_admin_inner(mut ctx: RenderContext, payload: AdminPayload) -> anyhow::Result<View> {
    if !ctx.is_admin {
        return Ok(access_denied_view(ctx, Payload::Home));
    }

    match payload {
        AdminPayload::WizardActiveDays => super::screens::admin::list_actions::render_recording_rule_wizard_days(ctx).await,
        AdminPayload::WizardToggleActiveDay { day } => {
            update_current_wizard(&ctx,|wizard| { if day < 7 { let days = wizard.active_time.days_mask ^ (1_i64 << day); if days != 0 { wizard.active_time.days_mask = days; } } })?;
            super::screens::admin::list_actions::render_recording_rule_wizard_days(ctx).await
        }
        AdminPayload::WizardTogglePreRoll => {
            update_current_wizard(&ctx,|wizard| wizard.pre_roll_enabled = Some(!wizard.pre_roll_enabled.unwrap_or(false)))?;
            super::screens::admin::list_actions::render_recording_rule_wizard_confirm(ctx).await
        }

        AdminPayload::WizardDraft { .. } | AdminPayload::WizardResume { .. } | AdminPayload::WizardNew { .. } => Ok(access_denied_view(ctx, Payload::Home)),
        AdminPayload::ActionGroupsPage { page } => super::screens::action_groups::render_admin_list_page(ctx, Some(page)).await,
        AdminPayload::RoomCamerasPage { room, page } => super::screens::admin::list_actions::render_room_cameras_page(ctx, room, Some(page)).await,
        AdminPayload::ListActions => Ok(super::screens::admin::list_actions::render(ctx).await?),
        AdminPayload::ListUsersPage { page } => super::screens::admin::list_actions::render_users_page(ctx, Some(page)).await,
        AdminPayload::EditUserAlias { id } => super::screens::admin::list_actions::render_user_alias_input(ctx, id).await,
        AdminPayload::ListUsers => {
            Ok(super::screens::admin::list_actions::render_users(ctx).await?)
        }
        AdminPayload::Status => Ok(super::screens::admin::list_actions::render_status(ctx).await?),
        AdminPayload::ConfirmBackup => {
            Ok(super::screens::admin::list_actions::render_confirm_action(
                ctx,
                "Backup базы данных",
                "Создать резервную копию SQLite базы данных?",
                Payload::Admin(AdminPayload::CreateBackup),
                Payload::Admin(AdminPayload::Status),
            ))
        }
        AdminPayload::CreateBackup => {
            let path = crate::db::create_timestamped_backup(&ctx.config.db).await?;
            let mut view = super::screens::admin::list_actions::render_status(ctx).await?;
            view.notice = Some(format!("Backup создан: {}", path.display()));
            Ok(view)
        }
        AdminPayload::PromptAddUser => Ok(super::screens::admin::list_actions::render_user_input(
            ctx,
            State::AddUser { user_id: 0 },
            "Добавление пользователя",
            "Введите Telegram ID пользователя, которому нужно открыть доступ.",
            Payload::Admin(AdminPayload::PromptAddUser),
            Payload::Admin(AdminPayload::ListUsers),
        )),
        AdminPayload::PromptDeleteUser => {
            Ok(super::screens::admin::list_actions::render_user_input(
                ctx,
                State::DeleteUser { user_id: 0 },
                "Удаление пользователя",
                "Введите Telegram ID пользователя, у которого нужно забрать доступ.",
                Payload::Admin(AdminPayload::PromptDeleteUser),
                Payload::Admin(AdminPayload::ListUsers),
            ))
        }
        AdminPayload::AddUser { id } => {
            crate::db::add_user(id, &ctx.config.db).await?;
            let mut view = super::screens::admin::list_actions::render_users(ctx).await?;
            view.notice = Some(format!("Пользователь {} добавлен", id));
            Ok(view)
        }
        AdminPayload::CameraRooms => {
            Ok(super::screens::admin::list_actions::render_camera_rooms(ctx).await?)
        }
        AdminPayload::RoomCameras { room } => {
            Ok(super::screens::admin::list_actions::render_room_cameras(ctx, room).await?)
        }
        AdminPayload::RoomCameraDetail { room, camera }
        | AdminPayload::RoomCameraSnapshot { room, camera }
        | AdminPayload::RoomCameraClip { room, camera, .. } => Ok(
            super::screens::admin::list_actions::render_room_camera_detail(ctx, room, camera)
                .await?,
        ),
        AdminPayload::SetCameraManualArchive {
            room, camera, enabled,
        } => {
            db::cameras::set_manual_clip_archive(camera, room, enabled, &ctx.config.db).await?;
            super::screens::admin::list_actions::render_room_camera_detail(ctx, room, camera).await
        }
        AdminPayload::PromptAddCamera { room } => {
            Ok(super::screens::admin::list_actions::render_add_camera_input(ctx, room).await?)
        }
        AdminPayload::RecordingRules { room } => {
            Ok(super::screens::admin::list_actions::render_recording_rules(ctx, room).await?)
        }
        AdminPayload::RecordingRuleDetail { room, rule } => Ok(
            super::screens::admin::list_actions::render_recording_rule_detail(ctx, room, rule)
                .await?,
        ),
        AdminPayload::PromptAddRecordingRule { room } => Ok(
            super::screens::admin::list_actions::render_add_recording_rule_input(ctx, room).await?,
        ),
        AdminPayload::StartRecordingRuleWizard { room } => Ok(
            super::screens::admin::list_actions::render_recording_rule_wizard_start(ctx, room)
                .await?,
        ),
        AdminPayload::WizardPickCamera { room, camera } => Ok(
            super::screens::admin::list_actions::render_recording_rule_wizard_entities(
                ctx, room, camera,
            )
            .await?,
        ),
        AdminPayload::WizardSourcePage { page } => Ok(
            super::screens::admin::list_actions::render_recording_rule_wizard_source_page(
                ctx, page,
            )
            .await?,
        ),
        AdminPayload::WizardPickEntity {
            room,
            camera,
            device,
        } => Ok(
            super::screens::admin::list_actions::render_recording_rule_wizard_modes(
                ctx, room, camera, device,
            )
            .await?,
        ),
        AdminPayload::WizardPickMode {
            room,
            camera,
            device,
            mode,
        } => Ok(
            super::screens::admin::list_actions::render_recording_rule_wizard_tail(
                ctx, room, camera, device, mode,
            )
            .await?,
        ),
        AdminPayload::WizardPickTail {
            room,
            camera,
            device,
            mode,
            tail,
        } => Ok(
            super::screens::admin::list_actions::render_recording_rule_wizard_retention(
                ctx, room, camera, device, mode, tail,
            )
            .await?,
        ),
        AdminPayload::WizardPickRetention {
            room,
            camera,
            device,
            mode,
            tail,
            retention,
        } => render_wizard_compat_active_time(
            ctx, room, camera, device, mode, tail, retention, None,
        )
        .await,
        AdminPayload::WizardPickGroup {
            room,
            camera,
            device,
            mode,
            tail,
            retention,
            group,
        } => render_wizard_compat_active_time(
            ctx, room, camera, device, mode, tail, retention, group,
        )
        .await,
        AdminPayload::WizardAdvancedText {
            room,
            camera,
            device,
            mode,
            tail,
            retention,
            group,
        } => render_wizard_compat_active_time(
            ctx, room, camera, device, mode, tail, retention, group,
        )
        .await,
        AdminPayload::WizardCreateRule {
            room,
            camera,
            device,
            mode,
            tail,
            retention,
            group,
        } => render_wizard_compat_active_time(
            ctx, room, camera, device, mode, tail, retention, group,
        )
        .await,
        AdminPayload::WizardConditions => {
            Ok(super::screens::admin::list_actions::render_recording_rule_wizard_conditions(ctx)
                .await?)
        }
        AdminPayload::WizardAddCondition => Ok(
            super::screens::admin::list_actions::render_recording_rule_wizard_condition_entities(
                ctx,
            )
            .await?,
        ),
        AdminPayload::WizardConditionEntityPage { page } => Ok(
            super::screens::admin::list_actions::render_recording_rule_wizard_condition_entities_page(
                ctx, page,
            )
            .await?,
        ),
        AdminPayload::WizardPickConditionEntity { device } => Ok(
            super::screens::admin::list_actions::render_recording_rule_wizard_condition_operators(
                ctx, device,
            )
            .await?,
        ),
        AdminPayload::WizardPickConditionOperator { operator } => Ok(
            super::screens::admin::list_actions::render_recording_rule_wizard_condition_value_input(
                ctx, operator,
            )?,
        ),
        AdminPayload::WizardRemoveCondition { index } => {
            update_current_wizard(&ctx, |wizard| {
                let _ = wizard.remove_extra_condition(usize::from(index));
            })?;
            Ok(super::screens::admin::list_actions::render_recording_rule_wizard_conditions(ctx)
                .await?)
        }
        AdminPayload::WizardToggleLogic => {
            update_current_wizard(&ctx, |wizard| wizard.toggle_logic())?;
            Ok(super::screens::admin::list_actions::render_recording_rule_wizard_conditions(ctx)
                .await?)
        }
        AdminPayload::WizardNextTail => Ok(
            super::screens::admin::list_actions::render_recording_rule_wizard_tail_from_state(ctx)
                .await?,
        ),
        AdminPayload::WizardPickWizardTail { tail } => Ok(
            super::screens::admin::list_actions::render_recording_rule_wizard_retention_from_state(
                ctx, tail,
            )
            .await?,
        ),
        AdminPayload::WizardPickWizardRetention { retention } => {
            update_current_wizard(&ctx, |wizard| {
                wizard.retention_days = Some(retention);
            })?;
            Ok(
                super::screens::admin::list_actions::render_recording_rule_wizard_active_time_from_state(
                    ctx,
                    Some(retention),
                )
                .await?,
            )
        }
        AdminPayload::WizardActiveTime => Ok(
            super::screens::admin::list_actions::render_recording_rule_wizard_active_time_from_state(
                ctx, None,
            )
            .await?,
        ),
        AdminPayload::WizardPickActiveTimePreset { preset } => {
            let active_time = active_time_from_preset(preset)?;
            update_current_wizard(&ctx, |wizard| {
                wizard.active_time = db::camera_recording_rules::RecordingRuleActiveTime { days_mask: wizard.active_time.days_mask, ..active_time };
            })?;
            Ok(
                super::screens::admin::list_actions::render_recording_rule_wizard_groups_from_state(
                    ctx,
                )
                .await?,
            )
        }
        AdminPayload::WizardPromptActiveTimeCustom => Ok(
            super::screens::admin::list_actions::render_recording_rule_wizard_active_time_custom_input(
                ctx,
            )?,
        ),
        AdminPayload::WizardGroups => Ok(
            super::screens::admin::list_actions::render_recording_rule_wizard_groups_from_state(ctx)
                .await?,
        ),
        AdminPayload::EnsureDefaultRuleGroupsForWizard => {
            if current_wizard(&ctx).is_none() {
                let mut view = super::screens::admin::list_actions::render(ctx).await?;
                view.alert = Some("Сессия мастера устарела. Откройте мастер заново.".to_string());
                return Ok(view);
            }
            db::camera_recording_rule_groups::ensure_default_groups(&ctx.config.db).await?;
            let lang = ctx.lang;
            log_rule_group_activity(&ctx, 0, "rule_group.create_defaults", None).await;
            let mut view =
                super::screens::admin::list_actions::render_recording_rule_wizard_groups_from_state(
                    ctx,
                )
                .await?;
            view.notice = Some(t(lang, "admin.rule_groups.defaults_created").to_string());
            Ok(view)
        }
        AdminPayload::WizardCancel => cancel_current_wizard(ctx).await,
        AdminPayload::WizardToggleGroup { group } => {
            if current_wizard(&ctx).is_none() {
                return super::screens::admin::list_actions::render_recording_rule_wizard_groups_from_state(ctx)
                    .await;
            }
            if db::camera_recording_rule_groups::get_group(group, &ctx.config.db)
                .await?
                .is_none()
            {
                let lang = ctx.lang;
                let mut view =
                    super::screens::admin::list_actions::render_recording_rule_wizard_groups_from_state(
                        ctx,
                    )
                    .await?;
                view.alert = Some(t(lang, "admin.rule_groups.not_found").to_string());
                return Ok(view);
            }
            update_current_wizard(&ctx, |wizard| wizard.toggle_group(group))?;
            Ok(
                super::screens::admin::list_actions::render_recording_rule_wizard_groups_from_state(
                    ctx,
                )
                .await?,
            )
        }
        AdminPayload::WizardConfirmGroups => Ok(
            super::screens::admin::list_actions::render_recording_rule_wizard_confirm(ctx).await?,
        ),
        AdminPayload::WizardCreateCurrentRule => create_current_wizard_recording_rule(ctx).await,
        AdminPayload::WizardAdvancedCurrentText => Ok(
            super::screens::admin::list_actions::render_recording_rule_wizard_advanced(ctx)
                .await?,
        ),
        AdminPayload::RecordingRuleEditMenu { room, rule } => Ok(
            super::screens::admin::list_actions::render_recording_rule_edit_menu(ctx, room, rule)
                .await?,
        ),
        AdminPayload::RecordingRuleEditActiveTime { room, rule } => Ok(
            super::screens::admin::list_actions::render_recording_rule_active_time(
                ctx, room, rule,
            )
            .await?,
        ),
        AdminPayload::SetRecordingRuleActiveTimePreset { room, rule, preset } => {
            if !recording_rule_belongs_to_room(&ctx, room, rule).await? {
                return recording_rule_room_mismatch_view(ctx, room).await;
            }
            let active_time = active_time_from_preset(preset)?;
            db::camera_recording_rules::update_rule_active_time(
                rule,
                active_time,
                &ctx.config.db,
            )
            .await?;
            let action = if active_time.enabled {
                "recording_rule.active_time_update"
            } else {
                "recording_rule.active_time_reset"
            };
            let activity_message = active_time_log_message(active_time);
            log_recording_rule_activity(&ctx, rule, action, Some(&activity_message)).await;
            let mut view =
                super::screens::admin::list_actions::render_recording_rule_active_time(
                    ctx, room, rule,
                )
                .await?;
            view.notice = Some("Время активности обновлено".to_string());
            Ok(view)
        }
        AdminPayload::PromptRecordingRuleActiveTimeCustom { room, rule } => Ok(
            super::screens::admin::list_actions::render_recording_rule_active_time_custom_input(
                ctx, room, rule,
            )
            .await?,
        ),
        AdminPayload::RecordingRuleActiveDays { room, rule } => Ok(
            super::screens::admin::list_actions::render_recording_rule_active_days(ctx, room, rule)
                .await?,
        ),
        AdminPayload::ToggleRecordingRuleActiveDay { room, rule, day } => {
            if !recording_rule_belongs_to_room(&ctx, room, rule).await? {
                return recording_rule_room_mismatch_view(ctx, room).await;
            }
            let Some(current_rule) =
                db::camera_recording_rules::get_rule(rule, &ctx.config.db).await?
            else {
                return recording_rule_room_mismatch_view(ctx, room).await;
            };
            let active_time = current_rule.active_time();
            if !active_time.enabled
                || !db::camera_recording_rules::active_time_is_valid(active_time)
                || day > 6
            {
                let mut view =
                    super::screens::admin::list_actions::render_recording_rule_active_time(
                        ctx, room, rule,
                    )
                    .await?;
                view.alert = Some("Сначала выберите окно времени.".to_string());
                return Ok(view);
            }
            let bit = 1_i64 << day;
            let new_mask = active_time.days_mask ^ bit;
            if new_mask == 0 {
                let mut view =
                    super::screens::admin::list_actions::render_recording_rule_active_days(
                        ctx, room, rule,
                    )
                    .await?;
                view.alert = Some("Нужно выбрать хотя бы один день недели.".to_string());
                return Ok(view);
            }
            db::camera_recording_rules::update_rule_active_days_mask(
                rule,
                new_mask,
                &ctx.config.db,
            )
            .await?;
            log_recording_rule_activity(
                &ctx,
                rule,
                "recording_rule.active_time_update",
                Some("days_mask"),
            )
            .await;
            Ok(
                super::screens::admin::list_actions::render_recording_rule_active_days(
                    ctx, room, rule,
                )
                .await?,
            )
        }
        AdminPayload::RecordingRuleEditSensors { room, rule } => Ok(
            super::screens::admin::list_actions::render_recording_rule_edit_sensors(
                ctx, room, rule,
            )
            .await?,
        ),
        AdminPayload::RecordingRuleEditGroups { room, rule } => Ok(
            super::screens::admin::list_actions::render_recording_rule_edit_groups(
                ctx, room, rule,
            )
            .await?,
        ),
        AdminPayload::EnsureDefaultRuleGroupsForEdit { room, rule } => {
            if !recording_rule_belongs_to_room(&ctx, room, rule).await? {
                return recording_rule_room_mismatch_view(ctx, room).await;
            }
            db::camera_recording_rule_groups::ensure_default_groups(&ctx.config.db).await?;
            let lang = ctx.lang;
            log_rule_group_activity(&ctx, 0, "rule_group.create_defaults", None).await;
            let mut view =
                super::screens::admin::list_actions::render_recording_rule_edit_groups(
                    ctx, room, rule,
                )
                .await?;
            view.notice = Some(t(lang, "admin.rule_groups.defaults_created").to_string());
            Ok(view)
        }
        AdminPayload::ToggleRecordingRuleEditGroupItem { room, rule, group } => {
            if !recording_rule_belongs_to_room(&ctx, room, rule).await? {
                return recording_rule_room_mismatch_view(ctx, room).await;
            }
            if db::camera_recording_rule_groups::get_group(group, &ctx.config.db)
                .await?
                .is_none()
            {
                let lang = ctx.lang;
                let mut view =
                    super::screens::admin::list_actions::render_recording_rule_edit_groups(
                        ctx, room, rule,
                    )
                    .await?;
                view.alert = Some(t(lang, "admin.rule_groups.not_found").to_string());
                return Ok(view);
            }
            let selected =
                db::camera_recording_rule_groups::toggle_rule_in_group(rule, group, &ctx.config.db)
                    .await?;
            let activity_message = format!("rule {}", rule);
            log_rule_group_activity(
                &ctx,
                group,
                if selected {
                    "rule_group.add_rule"
                } else {
                    "rule_group.remove_rule"
                },
                Some(&activity_message),
            )
            .await;
            let mut view =
                super::screens::admin::list_actions::render_recording_rule_edit_groups(
                    ctx, room, rule,
                )
                .await?;
            view.notice = Some(if selected {
                "Правило добавлено в группу".to_string()
            } else {
                "Правило убрано из группы".to_string()
            });
            Ok(view)
        }
        AdminPayload::RecordingRuleEditSensorPage { room, rule, page } => Ok(
            super::screens::admin::list_actions::render_recording_rule_edit_sensor_page(
                ctx, room, rule, page,
            )
            .await?,
        ),
        AdminPayload::RecordingRuleEditPickSensor { room, rule, device } => Ok(
            super::screens::admin::list_actions::render_recording_rule_edit_sensor_operators(
                ctx, room, rule, device,
            )
            .await?,
        ),
        AdminPayload::RecordingRuleEditPickSensorOperator {
            room,
            rule,
            device,
            operator,
        } => Ok(
            super::screens::admin::list_actions::render_recording_rule_edit_sensor_value_input(
                ctx, room, rule, device, operator,
            )
            .await?,
        ),
        AdminPayload::PromptEditRecordingRuleNumber { room, rule, field } => Ok(
            super::screens::admin::list_actions::render_edit_recording_rule_number_input(
                ctx, room, rule, field,
            )
            .await?,
        ),
        AdminPayload::CycleRecordingRuleLogic { room, rule } => {
            let Some(current_rule) =
                db::camera_recording_rules::get_rule_for_room(rule, room, &ctx.config.db).await?
            else {
                return recording_rule_room_mismatch_view(ctx, room).await;
            };
            let next_logic = match current_rule.logic() {
                db::camera_recording_rules::ConditionLogic::All => {
                    db::camera_recording_rules::ConditionLogic::Any
                }
                db::camera_recording_rules::ConditionLogic::Any => {
                    db::camera_recording_rules::ConditionLogic::All
                }
            };
            db::camera_recording_rules::update_rule_logic(rule, next_logic, &ctx.config.db)
                .await?;
            Ok(
                super::screens::admin::list_actions::render_recording_rule_edit_sensors(
                    ctx, room, rule,
                )
                .await?,
            )
        },
        AdminPayload::DeleteRecordingRuleCondition {
            room,
            rule,
            condition,
        } => {
            if !recording_rule_belongs_to_room(&ctx, room, rule).await? {
                return recording_rule_room_mismatch_view(ctx, room).await;
            }
            let result =
                db::camera_recording_rules::delete_condition(rule, condition, &ctx.config.db)
                    .await;
            let mut view =
                super::screens::admin::list_actions::render_recording_rule_edit_sensors(
                    ctx, room, rule,
                )
                .await?;
            match result {
                Ok(()) => view.notice = Some("Сенсор удален из правила".to_string()),
                Err(error) => view.alert = Some(format!("Не удалось удалить сенсор: {}", error)),
            }
            Ok(view)
        }
        AdminPayload::PromptEditRecordingRule { room, rule } => Ok(
            super::screens::admin::list_actions::render_edit_recording_rule_input(ctx, room, rule)
                .await?,
        ),
        AdminPayload::ToggleRecordingRule { room, rule } => {
            if !recording_rule_belongs_to_room(&ctx, room, rule).await? {
                return recording_rule_room_mismatch_view(ctx, room).await;
            }
            db::camera_recording_rules::toggle_rule_enabled(rule, &ctx.config.db).await?;
            Ok(super::screens::admin::list_actions::render_recording_rules(ctx, room).await?)
        }
        AdminPayload::ToggleRecordingRuleNotify { room, rule } => {
            if !recording_rule_belongs_to_room(&ctx, room, rule).await? {
                return recording_rule_room_mismatch_view(ctx, room).await;
            }
            db::camera_recording_rules::toggle_rule_notifications(rule, &ctx.config.db).await?;
            Ok(
                super::screens::admin::list_actions::render_recording_rule_detail(ctx, room, rule)
                    .await?,
            )
        }
        AdminPayload::DuplicateRecordingRule { room, rule } => {
            if !recording_rule_belongs_to_room(&ctx, room, rule).await? {
                return recording_rule_room_mismatch_view(ctx, room).await;
            }
            let new_rule_id =
                db::camera_recording_rules::duplicate_rule(rule, &ctx.config.db).await?;
            let mut view = super::screens::admin::list_actions::render_recording_rule_detail(
                ctx,
                room,
                new_rule_id,
            )
            .await?;
            view.notice = Some("Копия правила создана".to_string());
            Ok(view)
        }
        AdminPayload::TestRecordingRule { room, rule } => Ok(
            super::screens::admin::list_actions::render_recording_rule_test(ctx, room, rule)
                .await?,
        ),
        AdminPayload::ToggleRecordingRuleNoise { room, rule } => {
            if !recording_rule_belongs_to_room(&ctx, room, rule).await? {
                return recording_rule_room_mismatch_view(ctx, room).await;
            }
            db::camera_recording_rules::toggle_rule_noise(rule, &ctx.config.db).await?;
            Ok(
                super::screens::admin::list_actions::render_recording_rule_detail(ctx, room, rule)
                    .await?,
            )
        }
        AdminPayload::ToggleRecordingRulePreRoll { room, rule } => {
            if !recording_rule_belongs_to_room(&ctx, room, rule).await? {
                return recording_rule_room_mismatch_view(ctx, room).await;
            }
            db::camera_recording_rules::toggle_rule_pre_roll(rule, &ctx.config.db).await?;
            Ok(
                super::screens::admin::list_actions::render_recording_rule_detail(ctx, room, rule)
                    .await?,
            )
        }
        AdminPayload::CameraHealth { room, camera } => Ok(
            super::screens::admin::list_actions::render_camera_health(ctx, room, camera).await?,
        ),
        AdminPayload::CheckCameraHealth { room, camera } => {
            let lang = ctx.lang;
            super::handlers::spawn_camera_health_check(ctx.user_id, camera, ctx.config.clone());
            let mut view =
                super::screens::admin::list_actions::render_camera_health(ctx, room, camera)
                    .await?;
            view.notice = Some(t(lang, "admin.camera.health.check_started").to_string());
            Ok(view)
        }
        AdminPayload::ActivityLog { filter } => {
            Ok(super::screens::admin::list_actions::render_activity_log(ctx, filter).await?)
        }
        AdminPayload::ActionGroups => {
            Ok(super::screens::action_groups::render_admin_list(ctx).await?)
        }
        AdminPayload::ActionGroupDetail { group } => {
            Ok(super::screens::action_groups::render_group_detail(ctx, group, true).await?)
        }
        AdminPayload::PromptCreateActionGroup => {
            Ok(super::screens::action_groups::render_create_group_input(ctx))
        }
        AdminPayload::PromptRenameActionGroup { group } => {
            Ok(super::screens::action_groups::render_rename_group_input(ctx, group))
        }
        AdminPayload::ConfirmDeleteActionGroup { group } => {
            Ok(super::screens::action_groups::render_confirm_delete_group(ctx, group).await?)
        }
        AdminPayload::DeleteActionGroup { group } => {
            let lang = ctx.lang;
            let result = db::action_groups::delete_action_group(group, &ctx.config.db).await;
            if result.is_ok() {
                log_action_activity(
                    &ctx,
                    "action_group",
                    "action_group",
                    group,
                    "action_group.delete",
                    "ok",
                    None,
                )
                .await;
            }
            let mut view = super::screens::action_groups::render_admin_list(ctx).await?;
            match result {
                Ok(()) => {
                    view.notice =
                        Some(crate::i18n::t(lang, "action_groups.group_deleted").to_string())
                }
                Err(error) => view.alert = Some(error.to_string()),
            }
            Ok(view)
        }
        AdminPayload::ActionGroupItems {
            group,
            page,
            filter,
        } => Ok(
            super::screens::action_groups::render_group_items(ctx, group, page, filter).await?,
        ),
        AdminPayload::ToggleActionGroupItem {
            group,
            device,
            page,
            filter,
        } => {
            let result =
                db::action_groups::toggle_action_group_item(group, device, &ctx.config.db).await;
            if let Ok(selected) = result.as_ref() {
                let message = format!("device {}", device);
                log_action_activity(
                    &ctx,
                    "action_group",
                    "action_group",
                    group,
                    if *selected {
                        "action_group.add_item"
                    } else {
                        "action_group.remove_item"
                    },
                    "ok",
                    Some(&message),
                )
                .await;
            }
            let mut view =
                super::screens::action_groups::render_group_items(ctx, group, page, filter).await?;
            if let Err(error) = result {
                view.alert = Some(error.to_string());
            }
            Ok(view)
        }
        AdminPayload::ToggleActionGroupAccess { group } => {
            let result = db::action_groups::toggle_action_group_access(group, &ctx.config.db).await;
            if let Ok(scope) = result.as_ref() {
                log_action_activity(
                    &ctx,
                    "action_group",
                    "action_group",
                    group,
                    "action_group.access_update",
                    "ok",
                    Some(scope),
                )
                .await;
            }
            let mut view =
                super::screens::action_groups::render_group_detail(ctx, group, true).await?;
            if let Err(error) = result {
                view.alert = Some(error.to_string());
            }
            Ok(view)
        }
        AdminPayload::ToggleActionGroupEnabled { group } => {
            let result =
                db::action_groups::toggle_action_group_enabled(group, &ctx.config.db).await;
            if let Ok(enabled) = result.as_ref() {
                let message = if *enabled { "enabled" } else { "paused" };
                log_action_activity(
                    &ctx,
                    "action_group",
                    "action_group",
                    group,
                    "action_group.enabled_update",
                    "ok",
                    Some(message),
                )
                .await;
            }
            let mut view =
                super::screens::action_groups::render_group_detail(ctx, group, true).await?;
            if let Err(error) = result {
                view.alert = Some(error.to_string());
            }
            Ok(view)
        }
        AdminPayload::ExecuteActionGroup { group, command } => {
            let result = crate::core::action_groups::execute_action_group(
                group,
                command,
                crate::core::action_groups::ActionActor::User(ctx.user_id),
                ctx.config.clone(),
            )
            .await;
            let mut view =
                super::screens::action_groups::render_group_detail(ctx, group, true).await?;
            match result {
                Ok(result) if result.status() == "ok" => view.notice = Some(result.user_message()),
                Ok(result) => view.alert = Some(result.user_message()),
                Err(error) => view.alert = Some(error.to_string()),
            }
            Ok(view)
        }
        AdminPayload::HaNativeActionDetail { action } => {
            Ok(super::screens::action_groups::render_ha_native_detail(ctx, action, true).await?)
        }
        AdminPayload::ToggleHaNativeActionAccess { action } => {
            let result =
                db::action_groups::toggle_ha_native_target_access(action, &ctx.config.db).await;
            if let Ok(scope) = result.as_ref() {
                log_action_activity(
                    &ctx,
                    "ha_native_target",
                    "ha_native_target",
                    action,
                    "ha_native_target.access_update",
                    "ok",
                    Some(scope),
                )
                .await;
            }
            let mut view =
                super::screens::action_groups::render_ha_native_detail(ctx, action, true).await?;
            if let Err(error) = result {
                view.alert = Some(error.to_string());
            }
            Ok(view)
        }
        AdminPayload::ToggleHaNativeActionEnabled { action } => {
            let result =
                db::action_groups::toggle_ha_native_target_enabled(action, &ctx.config.db).await;
            if let Ok(enabled) = result.as_ref() {
                let message = if *enabled { "enabled" } else { "paused" };
                log_action_activity(
                    &ctx,
                    "ha_native_target",
                    "ha_native_target",
                    action,
                    "ha_native_target.enabled_update",
                    "ok",
                    Some(message),
                )
                .await;
            }
            let mut view =
                super::screens::action_groups::render_ha_native_detail(ctx, action, true).await?;
            if let Err(error) = result {
                view.alert = Some(error.to_string());
            }
            Ok(view)
        }
        AdminPayload::PromptHaNativeActionAlias { action } => {
            Ok(super::screens::action_groups::render_ha_alias_input(ctx, action))
        }
        AdminPayload::ResetHaNativeActionAlias { action } => {
            let result =
                db::action_groups::reset_ha_native_target_alias(action, &ctx.config.db).await;
            if result.is_ok() {
                log_action_activity(
                    &ctx,
                    "ha_native_target",
                    "ha_native_target",
                    action,
                    "ha_native_target.alias_reset",
                    "ok",
                    None,
                )
                .await;
            }
            let mut view =
                super::screens::action_groups::render_ha_native_detail(ctx, action, true).await?;
            if let Err(error) = result {
                view.alert = Some(error.to_string());
            }
            Ok(view)
        }
        AdminPayload::ExecuteHaNativeAction { action } => {
            let result = crate::core::action_groups::execute_ha_native_target(
                action,
                crate::core::action_groups::ActionActor::User(ctx.user_id),
                ctx.config.clone(),
            )
            .await;
            let mut view =
                super::screens::action_groups::render_ha_native_detail(ctx, action, true).await?;
            match result {
                Ok(result) if result.status() == "ok" => view.notice = Some(result.user_message()),
                Ok(result) => view.alert = Some(result.user_message()),
                Err(error) => view.alert = Some(error.to_string()),
            }
            Ok(view)
        }
        AdminPayload::ActionSchedules { target } => {
            Ok(super::screens::action_groups::render_schedules(ctx, target).await?)
        }
        AdminPayload::ActionScheduleDetail { target, schedule } => Ok(
            super::screens::action_groups::render_schedule_detail(ctx, target, schedule).await?,
        ),
        AdminPayload::PromptCreateActionScheduleTime { target, command } => Ok(
            super::screens::action_groups::render_schedule_time_input(ctx, target, command).await?,
        ),
        AdminPayload::PromptEditActionScheduleTime { target, schedule } => Ok(
            super::screens::action_groups::render_edit_schedule_time_input(ctx, target, schedule)
                .await?,
        ),
        AdminPayload::ToggleActionScheduleDay { target, schedule, .. }
        | AdminPayload::CycleActionScheduleCommand { target, schedule } => {
            super::schedule_drafts::route(ctx, super::schedule_drafts::SchedulePayload::Edit { target, schedule }).await
        }
        AdminPayload::ToggleActionScheduleEnabled { target, schedule } => {
            let lang = ctx.lang;
            let Some(current) = db::action_groups::get_action_schedule(schedule, &ctx.config.db).await?
            else {
                let mut view = super::screens::action_groups::render_schedules(ctx, target).await?;
                view.alert =
                    Some(crate::i18n::t(lang, "action_groups.schedule_not_found").to_string());
                return Ok(view);
            };
            if current.target_ref()? != target {
                let mut view = super::screens::action_groups::render_schedules(ctx, target).await?;
                view.alert =
                    Some(crate::i18n::t(lang, "action_groups.schedule_not_found").to_string());
                return Ok(view);
            }
            let enabled =
                db::action_groups::toggle_action_schedule_enabled(schedule, &ctx.config.db).await?;
            let message = if enabled { "enabled" } else { "paused" };
            log_action_activity(
                &ctx,
                "action_group",
                "action_schedule",
                schedule,
                "action_group.schedule_enabled_update",
                "ok",
                Some(message),
            )
            .await;
            Ok(
                super::screens::action_groups::render_schedule_detail(ctx, target, schedule)
                    .await?,
            )
        }
        AdminPayload::ConfirmDeleteActionSchedule { target, schedule } => Ok(
            super::screens::action_groups::render_confirm_delete_schedule(ctx, target, schedule)
                .await?,
        ),
        AdminPayload::DeleteActionSchedule { target, schedule } => {
            let lang = ctx.lang;
            let schedule_matches = db::action_groups::get_action_schedule(schedule, &ctx.config.db)
                .await?
                .map(|current| current.target_ref())
                .transpose()?
                .is_some_and(|current_target| current_target == target);
            if !schedule_matches {
                let mut view = super::screens::action_groups::render_schedules(ctx, target).await?;
                view.alert =
                    Some(crate::i18n::t(lang, "action_groups.schedule_not_found").to_string());
                return Ok(view);
            }
            let result = db::action_groups::delete_action_schedule(schedule, &ctx.config.db).await;
            if result.is_ok() {
                log_action_activity(
                    &ctx,
                    "action_group",
                    "action_schedule",
                    schedule,
                    "action_group.schedule_delete",
                    "ok",
                    None,
                )
                .await;
            }
            let mut view = super::screens::action_groups::render_schedules(ctx, target).await?;
            match result {
                Ok(()) => {
                    view.notice =
                        Some(crate::i18n::t(lang, "action_groups.schedule_deleted").to_string())
                }
                Err(error) => view.alert = Some(error.to_string()),
            }
            Ok(view)
        }
        AdminPayload::RecordingRuleGroups => {
            Ok(super::screens::admin::list_actions::render_recording_rule_groups(ctx).await?)
        }
        AdminPayload::RecordingRuleGroupsForRoom { room } => Ok(
            super::screens::admin::list_actions::render_recording_rule_groups_for_room(ctx, room)
                .await?,
        ),
        AdminPayload::RecordingRuleGroupDetail { group } => Ok(
            super::screens::admin::list_actions::render_recording_rule_group_detail(ctx, group)
                .await?,
        ),
        AdminPayload::RecordingRuleGroupDetailForRoom { room, group } => Ok(
            super::screens::admin::list_actions::render_recording_rule_group_detail_for_room(
                ctx, room, group,
            )
            .await?,
        ),
        AdminPayload::RecordingRuleGroupRules {
            group,
            page,
            filter,
        } => Ok(
            super::screens::admin::list_actions::render_recording_rule_group_rules(
                ctx, group, page, filter,
            )
            .await?,
        ),
        AdminPayload::RecordingRuleGroupRulesForRoom {
            room,
            group,
            page,
            filter,
        } => Ok(
            super::screens::admin::list_actions::render_recording_rule_group_rules_for_room(
                ctx, room, group, page, filter,
            )
            .await?,
        ),
        AdminPayload::PromptCreateRecordingRuleGroup => Ok(
            super::screens::admin::list_actions::render_create_recording_rule_group_input(
                ctx, None,
            )
            .await?,
        ),
        AdminPayload::PromptCreateRecordingRuleGroupForRoom { room } => Ok(
            super::screens::admin::list_actions::render_create_recording_rule_group_input(
                ctx,
                Some(room),
            )
            .await?,
        ),
        AdminPayload::PromptCreateRecordingRuleGroupForWizard => Ok(
            super::screens::admin::list_actions::render_create_recording_rule_group_for_wizard_input(
                ctx,
            )
            .await?,
        ),
        AdminPayload::PromptCreateRecordingRuleGroupForEdit { room, rule } => Ok(
            super::screens::admin::list_actions::render_create_recording_rule_group_for_edit_input(
                ctx, room, rule,
            )
            .await?,
        ),
        AdminPayload::PromptRenameRecordingRuleGroup { group } => Ok(
            super::screens::admin::list_actions::render_rename_recording_rule_group_input(
                ctx, None, group,
            )
            .await?,
        ),
        AdminPayload::PromptRenameRecordingRuleGroupForRoom { room, group } => Ok(
            super::screens::admin::list_actions::render_rename_recording_rule_group_input(
                ctx,
                Some(room),
                group,
            )
            .await?,
        ),
        AdminPayload::ToggleRecordingRuleGroup { group } => {
            let lang = ctx.lang;
            match db::camera_recording_rule_groups::toggle_group_enabled(
                    group, ctx.user_id, ctx.config.root_user, &ctx.admission_generation, &ctx.config.db,
                )
                .await
            {
                Ok(enabled) => {
                    log_rule_group_activity(
                        &ctx,
                        group,
                        if enabled {
                            "rule_group.enable"
                        } else {
                            "rule_group.pause"
                        },
                        None,
                    )
                    .await;
                    let mut view =
                        super::screens::admin::list_actions::render_recording_rule_group_detail(
                            ctx, group,
                        )
                        .await?;
                    view.notice = Some(recording_rule_group_toggle_notice(lang, enabled));
                    Ok(view)
                }
                Err(error) => {
                    let mut view =
                        super::screens::admin::list_actions::render_recording_rule_groups(ctx)
                            .await?;
                    view.alert = Some(recording_rule_group_toggle_error(lang, &error));
                    Ok(view)
                }
            }
        }
        AdminPayload::ToggleRecordingRuleGroupForRoom { room, group } => {
            let lang = ctx.lang;
            match db::camera_recording_rule_groups::toggle_group_enabled(
                    group, ctx.user_id, ctx.config.root_user, &ctx.admission_generation, &ctx.config.db,
                )
                .await
            {
                Ok(enabled) => {
                    log_rule_group_activity(
                        &ctx,
                        group,
                        if enabled {
                            "rule_group.enable"
                        } else {
                            "rule_group.pause"
                        },
                        None,
                    )
                    .await;
                    let mut view = super::screens::admin::list_actions::
                        render_recording_rule_group_detail_for_room(ctx, room, group)
                        .await?;
                    view.notice = Some(recording_rule_group_toggle_notice(lang, enabled));
                    Ok(view)
                }
                Err(error) => {
                    let mut view =
                        super::screens::admin::list_actions::render_recording_rule_groups_for_room(
                            ctx, room,
                        )
                        .await?;
                    view.alert = Some(recording_rule_group_toggle_error(lang, &error));
                    Ok(view)
                }
            }
        }
        AdminPayload::ToggleRecordingRuleGroupDetail { group } => {
            let lang = ctx.lang;
            let enabled =
                db::camera_recording_rule_groups::toggle_group_enabled(
                    group, ctx.user_id, ctx.config.root_user, &ctx.admission_generation, &ctx.config.db,
                )
                    .await?;
            log_rule_group_activity(
                &ctx,
                group,
                if enabled {
                    "rule_group.enable"
                } else {
                    "rule_group.pause"
                },
                None,
            )
            .await;
            let mut view =
                super::screens::admin::list_actions::render_recording_rule_group_detail(
                    ctx, group,
                )
                .await?;
            view.notice = Some(recording_rule_group_toggle_notice(lang, enabled));
            Ok(view)
        }
        AdminPayload::ToggleRecordingRuleGroupDetailForRoom { room, group } => {
            let lang = ctx.lang;
            let enabled =
                db::camera_recording_rule_groups::toggle_group_enabled(
                    group, ctx.user_id, ctx.config.root_user, &ctx.admission_generation, &ctx.config.db,
                )
                    .await?;
            log_rule_group_activity(
                &ctx,
                group,
                if enabled {
                    "rule_group.enable"
                } else {
                    "rule_group.pause"
                },
                None,
            )
            .await;
            let mut view =
                super::screens::admin::list_actions::render_recording_rule_group_detail_for_room(
                    ctx, room, group,
                )
                .await?;
            view.notice = Some(recording_rule_group_toggle_notice(lang, enabled));
            Ok(view)
        }
        AdminPayload::CycleRecordingRuleGroupAccess { group } => {
            let access_scope =
                db::camera_recording_rule_groups::cycle_group_access_scope(group, &ctx.config.db)
                    .await?;
            log_rule_group_activity(&ctx, group, "rule_group.access_update", Some(&access_scope))
                .await;
            let mut view =
                super::screens::admin::list_actions::render_recording_rule_group_detail(
                    ctx, group,
                )
                .await?;
            view.notice = Some("Доступ группы обновлен".to_string());
            Ok(view)
        }
        AdminPayload::CycleRecordingRuleGroupAccessForRoom { room, group } => {
            let access_scope =
                db::camera_recording_rule_groups::cycle_group_access_scope(group, &ctx.config.db)
                    .await?;
            log_rule_group_activity(&ctx, group, "rule_group.access_update", Some(&access_scope))
                .await;
            let mut view =
                super::screens::admin::list_actions::render_recording_rule_group_detail_for_room(
                    ctx, room, group,
                )
                .await?;
            view.notice = Some("Доступ группы обновлен".to_string());
            Ok(view)
        }
        AdminPayload::ConfirmDeleteRecordingRuleGroup { group } => {
            let lang = ctx.lang;
            Ok(super::screens::admin::list_actions::render_confirm_action(
                ctx,
                t(lang, "admin.rule_groups.delete_title"),
                t(lang, "admin.rule_groups.delete_confirm"),
                Payload::Admin(AdminPayload::DeleteRecordingRuleGroup { group }),
                Payload::Admin(AdminPayload::RecordingRuleGroupDetail { group }),
            ))
        }
        AdminPayload::ConfirmDeleteRecordingRuleGroupForRoom { room, group } => {
            let lang = ctx.lang;
            Ok(super::screens::admin::list_actions::render_confirm_action(
                ctx,
                t(lang, "admin.rule_groups.delete_title"),
                t(lang, "admin.rule_groups.delete_confirm"),
                Payload::Admin(AdminPayload::DeleteRecordingRuleGroupForRoom { room, group }),
                Payload::Admin(AdminPayload::RecordingRuleGroupDetailForRoom { room, group }),
            ))
        }
        AdminPayload::DeleteRecordingRuleGroup { group } => {
            let delete_result =
                db::camera_recording_rule_groups::delete_group(group, &ctx.config.db).await;
            let lang = ctx.lang;
            let (notice, alert) = match delete_result {
                Ok(()) => {
                    log_rule_group_activity(&ctx, group, "rule_group.delete", None).await;
                    (Some(t(lang, "admin.rule_groups.deleted").to_string()), None)
                }
                Err(error) => (None, Some(recording_rule_group_delete_error(lang, &error))),
            };
            let mut view =
                super::screens::admin::list_actions::render_recording_rule_groups(ctx).await?;
            view.notice = notice;
            view.alert = alert;
            Ok(view)
        }
        AdminPayload::DeleteRecordingRuleGroupForRoom { room, group } => {
            let delete_result =
                db::camera_recording_rule_groups::delete_group(group, &ctx.config.db).await;
            let lang = ctx.lang;
            let (notice, alert) = match delete_result {
                Ok(()) => {
                    log_rule_group_activity(&ctx, group, "rule_group.delete", None).await;
                    (Some(t(lang, "admin.rule_groups.deleted").to_string()), None)
                }
                Err(error) => (None, Some(recording_rule_group_delete_error(lang, &error))),
            };
            let mut view =
                super::screens::admin::list_actions::render_recording_rule_groups_for_room(
                    ctx, room,
                )
                .await?;
            view.notice = notice;
            view.alert = alert;
            Ok(view)
        }
        AdminPayload::ToggleRecordingRuleGroupRule {
            group,
            rule,
            page,
            filter,
        } => {
            if db::camera_recording_rule_groups::get_group(group, &ctx.config.db)
                .await?
                .is_none()
            {
                let lang = ctx.lang;
                let mut view =
                    super::screens::admin::list_actions::render_recording_rule_groups(ctx).await?;
                view.alert = Some(t(lang, "admin.rule_groups.not_found").to_string());
                return Ok(view);
            }
            if db::camera_recording_rules::get_rule(rule, &ctx.config.db)
                .await?
                .is_none()
            {
                let mut view =
                    super::screens::admin::list_actions::render_recording_rule_group_rules(
                        ctx, group, page, filter,
                    )
                    .await?;
                view.alert = Some("Правило не найдено или удалено".to_string());
                return Ok(view);
            }
            let selected =
                db::camera_recording_rule_groups::toggle_rule_in_group(rule, group, &ctx.config.db)
                    .await?;
            let activity_message = format!("rule {}", rule);
            log_rule_group_activity(
                &ctx,
                group,
                if selected {
                    "rule_group.add_rule"
                } else {
                    "rule_group.remove_rule"
                },
                Some(&activity_message),
            )
            .await;
            let mut view =
                super::screens::admin::list_actions::render_recording_rule_group_rules(
                    ctx, group, page, filter,
                )
                .await?;
            view.notice = Some(if selected {
                "Правило добавлено в группу".to_string()
            } else {
                "Правило убрано из группы".to_string()
            });
            Ok(view)
        }
        AdminPayload::ToggleRecordingRuleGroupRuleForRoom {
            room,
            group,
            rule,
            page,
            filter,
        } => {
            if !recording_rule_belongs_to_room(&ctx, room, rule).await? {
                return recording_rule_room_mismatch_view(ctx, room).await;
            }
            if db::camera_recording_rule_groups::get_group(group, &ctx.config.db)
                .await?
                .is_none()
            {
                let lang = ctx.lang;
                let mut view =
                    super::screens::admin::list_actions::render_recording_rule_groups_for_room(
                        ctx, room,
                    )
                    .await?;
                view.alert = Some(t(lang, "admin.rule_groups.not_found").to_string());
                return Ok(view);
            }
            let selected =
                db::camera_recording_rule_groups::toggle_rule_in_group(rule, group, &ctx.config.db)
                    .await?;
            let activity_message = format!("rule {}", rule);
            log_rule_group_activity(
                &ctx,
                group,
                if selected {
                    "rule_group.add_rule"
                } else {
                    "rule_group.remove_rule"
                },
                Some(&activity_message),
            )
            .await;
            let mut view =
                super::screens::admin::list_actions::render_recording_rule_group_rules_for_room(
                    ctx, room, group, page, filter,
                )
                .await?;
            view.notice = Some(if selected {
                "Правило добавлено в группу".to_string()
            } else {
                "Правило убрано из группы".to_string()
            });
            Ok(view)
        }
        AdminPayload::ToggleRuleGroupItem { room, rule, group } => {
            if !recording_rule_belongs_to_room(&ctx, room, rule).await? {
                return recording_rule_room_mismatch_view(ctx, room).await;
            }
            if db::camera_recording_rule_groups::get_group(group, &ctx.config.db)
                .await?
                .is_none()
            {
                let lang = ctx.lang;
                let mut view =
                    super::screens::admin::list_actions::render_recording_rule_detail(
                        ctx, room, rule,
                    )
                    .await?;
                view.alert = Some(t(lang, "admin.rule_groups.not_found").to_string());
                return Ok(view);
            }
            let selected =
                db::camera_recording_rule_groups::toggle_rule_in_group(rule, group, &ctx.config.db)
                    .await?;
            let activity_message = format!("rule {}", rule);
            log_rule_group_activity(
                &ctx,
                group,
                if selected {
                    "rule_group.add_rule"
                } else {
                    "rule_group.remove_rule"
                },
                Some(&activity_message),
            )
            .await;
            Ok(
                super::screens::admin::list_actions::render_recording_rule_detail(ctx, room, rule)
                    .await?,
            )
        }
        AdminPayload::EnsureDefaultRuleGroups => {
            db::camera_recording_rule_groups::ensure_default_groups(&ctx.config.db).await?;
            let lang = ctx.lang;
            log_rule_group_activity(&ctx, 0, "rule_group.create_defaults", None).await;
            let mut view =
                super::screens::admin::list_actions::render_recording_rule_groups(ctx).await?;
            view.notice = Some(t(lang, "admin.rule_groups.defaults_created").to_string());
            Ok(view)
        }
        AdminPayload::EnsureDefaultRuleGroupsForRoom { room } => {
            db::camera_recording_rule_groups::ensure_default_groups(&ctx.config.db).await?;
            let lang = ctx.lang;
            log_rule_group_activity(&ctx, 0, "rule_group.create_defaults", None).await;
            let mut view =
                super::screens::admin::list_actions::render_recording_rule_groups_for_room(
                    ctx, room,
                )
                .await?;
            view.notice = Some(t(lang, "admin.rule_groups.defaults_created").to_string());
            Ok(view)
        }
        AdminPayload::ToggleRecordingRuleDetail { room, rule } => {
            if !recording_rule_belongs_to_room(&ctx, room, rule).await? {
                return recording_rule_room_mismatch_view(ctx, room).await;
            }
            db::camera_recording_rules::toggle_rule_enabled(rule, &ctx.config.db).await?;
            Ok(
                super::screens::admin::list_actions::render_recording_rule_detail(ctx, room, rule)
                    .await?,
            )
        }
        AdminPayload::ConfirmDeleteRecordingRule { room, rule } => {
            Ok(super::screens::admin::list_actions::render_confirm_action(
                ctx,
                "Удаление правила записи",
                "Удалить правило событийной записи?",
                Payload::Admin(AdminPayload::DeleteRecordingRule { room, rule }),
                Payload::Admin(AdminPayload::RecordingRules { room }),
            ))
        }
        AdminPayload::DeleteRecordingRule { room, rule } => {
            if !recording_rule_belongs_to_room(&ctx, room, rule).await? {
                return recording_rule_room_mismatch_view(ctx, room).await;
            }
            db::camera_recording_rules::soft_delete_rule(rule, &ctx.config.db).await?;
            let mut view =
                super::screens::admin::list_actions::render_recording_rules(ctx, room).await?;
            view.notice = Some("Правило удалено".to_string());
            Ok(view)
        }
        AdminPayload::CycleRecordingDefaultRetention { room } => {
            cycle_setting(
                db::settings::CAMERA_RECORDING_DEFAULT_RETENTION_DAYS,
                &[7, 14, 30, 60, 90],
                30,
                &ctx.config.db,
            )
            .await?;
            Ok(super::screens::admin::list_actions::render_recording_rules(ctx, room).await?)
        }
        AdminPayload::CycleRecordingStorageQuota { room } => {
            cycle_setting(
                db::settings::CAMERA_RECORDING_MAX_STORAGE_MB,
                &[0, 1024, 5120, 10240],
                0,
                &ctx.config.db,
            )
            .await?;
            Ok(super::screens::admin::list_actions::render_recording_rules(ctx, room).await?)
        }
        AdminPayload::ConfirmDeleteCamera { room, camera } => {
            let camera_name = db::cameras::get_camera(camera, &ctx.config.db)
                .await?
                .map(|camera| camera.name)
                .unwrap_or_else(|| camera.to_string());

            Ok(super::screens::admin::list_actions::render_confirm_action(
                ctx,
                "Удаление камеры",
                &format!("Удалить камеру «{}»?", camera_name),
                Payload::Admin(AdminPayload::DeleteCamera { room, camera }),
                Payload::Admin(AdminPayload::RoomCameras { room }),
            ))
        }
        AdminPayload::DeleteCamera { room, camera } => {
            db::cameras::disable_camera(camera, &ctx.config.db).await?;
            let mut view =
                super::screens::admin::list_actions::render_room_cameras(ctx, room).await?;
            view.notice = Some("Камера удалена".to_string());
            Ok(view)
        }
        AdminPayload::UiBackground => {
            Ok(super::screens::admin::list_actions::render_ui_background(ctx).await?)
        }
        AdminPayload::SetUiBackgroundCamera { camera } => {
            let lang = ctx.lang;
            match camera {
                Some(camera_id) => {
                    if db::cameras::get_camera(camera_id, &ctx.config.db)
                        .await?
                        .is_none()
                    {
                        let mut view =
                            super::screens::admin::list_actions::render_ui_background(ctx).await?;
                        view.alert = Some(
                            crate::i18n::t(lang, "admin.ui_background.camera_missing").to_string(),
                        );
                        return Ok(view);
                    }

                    db::settings::set_i64(
                        db::settings::UI_BACKGROUND_CAMERA_ID,
                        camera_id,
                        &ctx.config.db,
                    )
                    .await?;
                }
                None => {
                    db::settings::delete(db::settings::UI_BACKGROUND_CAMERA_ID, &ctx.config.db)
                        .await?;
                }
            }

            crate::core::ui_background::clear(&ctx.config).await;
            let mut view = super::screens::admin::list_actions::render_ui_background(ctx).await?;
            view.notice = Some(crate::i18n::t(lang, "admin.ui_background.updated").to_string());
            Ok(view)
        }
        AdminPayload::CycleUiBackgroundInterval => {
            let lang = ctx.lang;
            let current = crate::core::ui_background::refresh_interval_s(&ctx.config).await;
            let next = crate::core::ui_background::next_interval(current);
            db::settings::set_i64(
                db::settings::UI_BACKGROUND_REFRESH_S,
                i64::from(next),
                &ctx.config.db,
            )
            .await?;
            crate::core::ui_background::clear(&ctx.config).await;
            let mut view = super::screens::admin::list_actions::render_ui_background(ctx).await?;
            view.notice = Some(format!(
                "{}: {}с",
                crate::i18n::t(lang, "admin.ui_background.interval_changed"),
                next
            ));
            Ok(view)
        }
        AdminPayload::SetUiBackgroundRtspFallback { camera, enabled } => {
            let selected = crate::core::ui_background::selected_camera_id(&ctx.config).await;
            if selected == Some(camera) {
                let key = db::settings::UI_BACKGROUND_RTSP_FALLBACK_CAMERA_ID;
                if enabled {
                    db::settings::set_i64(key, camera, &ctx.config.db).await?;
                } else {
                    db::settings::delete(key, &ctx.config.db).await?;
                }
                crate::core::ui_background::clear(&ctx.config).await;
            }
            super::screens::admin::list_actions::render_ui_background(ctx).await
        }
        AdminPayload::UserProfile { id } => {
            Ok(super::screens::admin::list_actions::render_user_profile(ctx, id).await?)
        }
        AdminPayload::CycleUserRole { id } => {
            if id != ctx.config.root_user {
                db::access::cycle_user_role(id, &ctx.config.db).await?;
            }

            Ok(super::screens::admin::list_actions::render_user_profile(ctx, id).await?)
        }
        AdminPayload::CycleUserLanguage { id } => {
            let new_lang =
                db::cycle_user_language(id, ctx.config.default_language, &ctx.config.db).await?;
            let alert_lang = if id == ctx.user_id {
                new_lang
            } else {
                ctx.lang
            };
            if id == ctx.user_id {
                ctx.lang = new_lang;
            }
            let mut view =
                super::screens::admin::list_actions::render_user_profile(ctx, id).await?;
            view.notice = Some(crate::i18n::t(alert_lang, "lang.changed").to_string());
            Ok(view)
        }
        AdminPayload::ToggleUserVoice { id } => {
            if id != ctx.config.root_user {
                let enabled = db::access::toggle_user_voice_access(id, &ctx.config.db).await?;
                let mut view =
                    super::screens::admin::list_actions::render_user_profile(ctx, id).await?;
                view.notice = Some(if enabled {
                    "Голосовые команды включены".to_string()
                } else {
                    "Голосовые команды выключены".to_string()
                });
                Ok(view)
            } else {
                let mut view =
                    super::screens::admin::list_actions::render_user_profile(ctx, id).await?;
                view.alert = Some("Root всегда может использовать голосовые команды".to_string());
                Ok(view)
            }
        }
        AdminPayload::ToggleUserQuietHours { id } => {
            let enabled =
                db::user_notification_schedule::toggle_quiet_hours(id, &ctx.config.db).await?;
            let mut view =
                super::screens::admin::list_actions::render_user_profile(ctx, id).await?;
            view.notice = Some(if enabled {
                "Тихие часы включены: 23:00-07:00, только critical".to_string()
            } else {
                "Тихие часы выключены".to_string()
            });
            Ok(view)
        }
        AdminPayload::CycleUserVoiceEngine { id } => {
            let engine = db::access::cycle_user_voice_command_engine(
                id,
                ctx.config.voice_command_engine,
                &ctx.config.db,
            )
            .await?;
            let mut view =
                super::screens::admin::list_actions::render_user_profile(ctx, id).await?;
            view.notice = Some(format!("Voice engine: {}", engine.label()));
            Ok(view)
        }
        AdminPayload::ResetUserAccess { id } => {
            let mut view = if id == ctx.config.root_user {
                let mut view =
                    super::screens::admin::list_actions::render_user_profile(ctx, id).await?;
                view.alert = Some("Root пользователя нельзя ограничить или сбросить".to_string());
                view
            } else {
                db::access::reset_user_access(id, &ctx.config.db).await?;
                let mut view =
                    super::screens::admin::list_actions::render_user_profile(ctx, id).await?;
                view.notice = Some(format!("Ограничения пользователя {} сброшены", id));
                view
            };
            view.payload = Payload::Admin(AdminPayload::UserProfile { id });
            Ok(view)
        }
        AdminPayload::UserRooms { id } => {
            Ok(super::screens::admin::list_actions::render_user_rooms(ctx, id).await?)
        }
        AdminPayload::ToggleUserRoomAccess { id, room } => {
            if id != ctx.config.root_user {
                db::access::toggle_room_view_access(id, room, &ctx.config.db).await?;
            }

            Ok(super::screens::admin::list_actions::render_user_rooms(ctx, id).await?)
        }
        AdminPayload::UserRoomDevices { id, room } => Ok(
            super::screens::admin::list_actions::render_user_room_devices(ctx, id, room).await?,
        ),
        AdminPayload::ToggleUserDeviceAccess { id, room, device } => {
            if id != ctx.config.root_user {
                let dev = db::devices::get_device_by_id(device, &ctx.config.db)
                    .await?
                    .context("Device not found")?;
                db::access::toggle_device_access_mode(id, &dev.entity_id, &ctx.config.db).await?;
            }

            Ok(
                super::screens::admin::list_actions::render_user_room_devices(ctx, id, room)
                    .await?,
            )
        }
        AdminPayload::InheritUserDeviceAccess { id, room, device } => {
            if id != ctx.config.root_user {
                let dev = db::devices::get_device_by_id(device, &ctx.config.db).await?.context("Device not found")?;
                db::access::inherit_device_access(id, &dev.entity_id, &ctx.config.db).await?;
            }
            super::screens::admin::list_actions::render_user_room_devices(ctx, id, room).await
        }
        AdminPayload::ToggleUserDeviceNotify { id, room, device } => {
            if id != ctx.config.root_user {
                let dev = db::devices::get_device_by_id(device, &ctx.config.db)
                    .await?
                    .context("Device not found")?;
                db::access::toggle_device_notify_access(id, &dev.entity_id, &ctx.config.db).await?;
            }

            Ok(
                super::screens::admin::list_actions::render_user_room_devices(ctx, id, room)
                    .await?,
            )
        }
        AdminPayload::ConfirmDeleteUser { id } => {
            Ok(super::screens::admin::list_actions::render_confirm_action(
                ctx,
                "Удаление пользователя",
                &format!("Удалить пользователя {} и все его подписки?", id),
                Payload::Admin(AdminPayload::DeleteUser { id }),
                Payload::Admin(AdminPayload::ListUsers),
            ))
        }
        AdminPayload::DeleteUser { id } => {
            let mut view = if id == ctx.config.root_user {
                let mut view = super::screens::admin::list_actions::render_users(ctx).await?;
                view.alert = Some("Root пользователя нельзя удалить".to_string());
                view
            } else {
                {
                    let _lifecycle = ctx.config.admission_lifecycle.lock().await;
                    crate::db::delete_user(id, &ctx.config.db).await?;
                    ctx.config.cancel_view_update(id);
                    ctx.config.sessions.remove(&id);
                    ctx.config.html_ui.clear(id);
                    ctx.config.html_ui.retry_delivery(id);
                    ctx.config.dialogue_generations.remove(&id);
                    if let Some((_, dialogue)) = ctx.config.active_dialogues.remove(&id) { let _ = dialogue.exit().await; }
                    // Keep the existing lock: in-flight jobs may still own its Arc.
                }
                let mut view = super::screens::admin::list_actions::render_users(ctx).await?;
                view.notice = Some(format!("Пользователь {} удален", id));
                view
            };
            view.payload = Payload::Admin(AdminPayload::ListUsers);
            Ok(view)
        }
    }
}

async fn recording_rule_belongs_to_room(
    ctx: &RenderContext,
    room_id: i64,
    rule_id: i64,
) -> anyhow::Result<bool> {
    Ok(
        db::camera_recording_rules::get_rule_for_room(rule_id, room_id, &ctx.config.db)
            .await?
            .is_some(),
    )
}

async fn recording_rule_room_mismatch_view(
    ctx: RenderContext,
    room_id: i64,
) -> anyhow::Result<View> {
    let mut view =
        super::screens::admin::list_actions::render_recording_rules(ctx, room_id).await?;
    view.alert = Some("Правило не найдено или не принадлежит выбранной комнате".to_string());
    Ok(view)
}

fn recording_rule_group_delete_error(lang: Language, error: &anyhow::Error) -> String {
    if error.to_string().contains("not found") {
        t(lang, "admin.rule_groups.not_found").to_string()
    } else {
        format!("{}: {}", t(lang, "admin.rule_groups.delete_failed"), error)
    }
}

fn recording_rule_group_toggle_notice(lang: Language, enabled: bool) -> String {
    t(
        lang,
        if enabled {
            "admin.rule_groups.enabled_notice"
        } else {
            "admin.rule_groups.paused_notice"
        },
    )
    .to_string()
}

fn recording_rule_group_toggle_error(lang: Language, error: &anyhow::Error) -> String {
    if error.to_string().contains("not found") {
        t(lang, "admin.rule_groups.not_found").to_string()
    } else {
        format!("{}: {}", t(lang, "admin.rule_groups.toggle_failed"), error)
    }
}

async fn log_rule_group_activity(
    ctx: &RenderContext,
    group_id: i64,
    action: &'static str,
    message: Option<&str>,
) {
    let entity_id = if group_id > 0 {
        Some(group_id.to_string())
    } else {
        None
    };
    let _ = db::activity_log::log(
        db::activity_log::NewActivity {
            user_id: Some(ctx.user_id),
            kind: "recording",
            entity_type: "rule_group",
            entity_id: entity_id.as_deref(),
            action,
            status: "ok",
            message,
        },
        &ctx.config.db,
    )
    .await;
}

async fn log_recording_rule_activity(
    ctx: &RenderContext,
    rule_id: i64,
    action: &'static str,
    message: Option<&str>,
) {
    let entity_id = rule_id.to_string();
    let _ = db::activity_log::log(
        db::activity_log::NewActivity {
            user_id: Some(ctx.user_id),
            kind: "recording",
            entity_type: "recording_rule",
            entity_id: Some(&entity_id),
            action,
            status: "ok",
            message,
        },
        &ctx.config.db,
    )
    .await;
}

async fn log_action_activity(
    ctx: &RenderContext,
    kind: &'static str,
    entity_type: &'static str,
    entity_id: i64,
    action: &'static str,
    status: &'static str,
    message: Option<&str>,
) {
    let entity_id = entity_id.to_string();
    let _ = db::activity_log::log(
        db::activity_log::NewActivity {
            user_id: Some(ctx.user_id),
            kind,
            entity_type,
            entity_id: Some(&entity_id),
            action,
            status,
            message,
        },
        &ctx.config.db,
    )
    .await;
}

fn active_time_from_preset(
    preset: RecordingRuleActiveTimePreset,
) -> anyhow::Result<db::camera_recording_rules::RecordingRuleActiveTime> {
    use db::camera_recording_rules::{RecordingRuleActiveTime, ACTIVE_TIME_ALL_DAYS_MASK};

    Ok(match preset {
        RecordingRuleActiveTimePreset::Always => RecordingRuleActiveTime::always(),
        RecordingRuleActiveTimePreset::Night => {
            RecordingRuleActiveTime::window(22 * 60, 7 * 60, ACTIVE_TIME_ALL_DAYS_MASK)?
        }
        RecordingRuleActiveTimePreset::Day => {
            RecordingRuleActiveTime::window(8 * 60, 20 * 60, ACTIVE_TIME_ALL_DAYS_MASK)?
        }
    })
}

fn active_time_log_message(
    active_time: db::camera_recording_rules::RecordingRuleActiveTime,
) -> String {
    if !active_time.enabled {
        return "always".to_string();
    }

    format!(
        "{}-{} mask={}",
        db::camera_recording_rules::format_minute(active_time.from_minute),
        db::camera_recording_rules::format_minute(active_time.to_minute),
        active_time.days_mask
    )
}

async fn cancel_current_wizard(ctx: RenderContext) -> anyhow::Result<View> {
    let wizard = current_wizard(&ctx);
    let room_id = wizard.as_ref().map(|wizard| wizard.room_id);
    if let Some(wizard) = wizard {
        if let Some(id) = wizard.draft_id {
            db::ui_drafts::cancel(id, ctx.user_id, wizard.revision, &ctx.config.db).await?;
        }
    }
    {
        if let Some(mut session) = ctx.config.sessions.get_mut(&ctx.user_id) {
            session.recording_rule_wizard = None;
        }
    }

    if let Some(room_id) = room_id.filter(|room_id| *room_id > 0) {
        let mut view =
            super::screens::admin::list_actions::render_recording_rules(ctx, room_id).await?;
        view.notice = Some("Создание правила отменено".to_string());
        Ok(view)
    } else {
        let mut view = super::screens::admin::list_actions::render(ctx).await?;
        view.notice = Some("Создание правила отменено".to_string());
        Ok(view)
    }
}

async fn create_current_wizard_recording_rule(ctx: RenderContext) -> anyhow::Result<View> {
    super::recording_rule_wizard::persist_draft(&ctx.config, ctx.user_id).await?;
    let Some((wizard, camera, source, source_mode, conditions)) =
        super::screens::admin::list_actions::wizard_summary_parts(&ctx).await?
    else {
        let mut view = super::screens::admin::list_actions::render(ctx).await?;
        view.alert = Some(
            "Проверьте камеру, источник и условия черновика. Остальные настройки сохранены.".into(),
        );
        return Ok(view);
    };
    let camera_id = camera.id;
    let tail_seconds = wizard.tail_seconds.unwrap_or(60);
    let max_segment_seconds = wizard
        .max_segment_seconds
        .unwrap_or(ctx.config.camera_recording_max_segment_seconds);
    let retention_days = wizard.retention_days.unwrap_or(30);
    if !(5..=ctx.config.camera_recording_max_tail_seconds).contains(&tail_seconds)
        || !(30..=ctx.config.camera_recording_max_segment_seconds).contains(&max_segment_seconds)
        || !(1..=365).contains(&retention_days)
        || wizard.cooldown_s.is_some_and(|value| value > 86400)
    {
        let mut view =
            super::screens::admin::list_actions::render_recording_rule_wizard_confirm(ctx).await?;
        view.alert = Some(
            "Параметры записи выходят за допустимые пределы. Исправьте их в черновике.".into(),
        );
        return Ok(view);
    }
    let name = wizard.effective_name(ctx.lang, &source.display_name, source_mode);
    let condition_drafts = conditions
        .iter()
        .map(
            |condition| db::camera_recording_rules::NewRecordingConditionDraft {
                entity_id: &condition.entity_id,
                operator: condition.operator,
                from_state: condition.from_state.as_deref(),
                to_state: condition.to_state.as_deref(),
                value: condition.value.as_deref(),
            },
        )
        .collect::<Vec<_>>();

    let pre_roll_enabled =
        db::settings::get_i64(db::settings::CAMERA_PRE_ROLL_ENABLED, &ctx.config.db)
            .await?
            .unwrap_or(0)
            != 0;

    let result = db::camera_recording_rules::commit_rule_draft(
        wizard.draft_id.context("Draft missing")?,
        ctx.user_id,
        wizard.revision,
        wizard.room_id,
        db::camera_recording_rules::NewRecordingRule {
            name: &name,
            camera_id,
            condition_logic: wizard.condition_logic,
            tail_seconds: i64::from(tail_seconds),
            max_segment_seconds: i64::from(max_segment_seconds),
            cooldown_s: i64::from(wizard.cooldown_s.unwrap_or_else(|| {
                crate::bot::recording_rule_wizard::default_cooldown_s(source_mode)
            })),
            retention_days: i64::from(retention_days),
            pre_roll_enabled: wizard.pre_roll_enabled.unwrap_or(pre_roll_enabled),
            pre_roll_seconds: wizard.pre_roll_seconds,
        },
        &condition_drafts,
        &wizard.group_ids,
        wizard.active_time,
        &ctx.config.db,
    )
    .await;
    let rule_id = match result {
        Ok(id) => id,
        Err(error) => {
            let mut view =
                super::screens::admin::list_actions::render_recording_rule_wizard_confirm(ctx)
                    .await?;
            view.alert = Some(format!(
                "Не удалось создать правило: {}. Черновик сохранён.",
                error
            ));
            return Ok(view);
        }
    };

    if let Some(mut session) = ctx.config.sessions.get_mut(&ctx.user_id) {
        if let Some(wizard) = session.recording_rule_wizard.as_mut() {
            wizard.committed_rule_id = Some(rule_id);
        }
    }

    let rule_id_text = rule_id.to_string();
    let _ = db::activity_log::log(
        db::activity_log::NewActivity {
            user_id: Some(ctx.user_id),
            kind: "recording",
            entity_type: "rule",
            entity_id: Some(&rule_id_text),
            action: "recording_rule_wizard_created",
            status: "ok",
            message: Some(&name),
        },
        &ctx.config.db,
    )
    .await;

    let mut view = super::screens::admin::list_actions::render_recording_rule_detail(
        ctx,
        wizard.room_id,
        rule_id,
    )
    .await?;
    view.notice = Some("Правило создано".to_string());
    Ok(view)
}

fn current_wizard(
    ctx: &RenderContext,
) -> Option<crate::bot::recording_rule_wizard::RecordingRuleWizard> {
    ctx.config
        .sessions
        .get(&ctx.user_id)
        .and_then(|session| session.recording_rule_wizard.clone())
}

fn update_current_wizard<F>(ctx: &RenderContext, update: F) -> anyhow::Result<bool>
where
    F: FnOnce(&mut crate::bot::recording_rule_wizard::RecordingRuleWizard),
{
    let Some(mut session) = ctx.config.sessions.get_mut(&ctx.user_id) else {
        log::warn!(
            "Recording rule wizard callback ignored for user {}: session is missing",
            ctx.user_id
        );
        return Ok(false);
    };
    let Some(wizard) = session.recording_rule_wizard.as_mut() else {
        log::warn!(
            "Recording rule wizard callback ignored for user {}: wizard is missing",
            ctx.user_id
        );
        return Ok(false);
    };
    update(wizard);
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
async fn render_wizard_compat_active_time(
    ctx: RenderContext,
    room: i64,
    camera: i64,
    device: i64,
    mode: WizardTriggerMode,
    tail: u32,
    retention: u32,
    group: Option<i64>,
) -> anyhow::Result<View> {
    match update_wizard_compat_selection(&ctx, room, camera, device, mode, tail, retention, group) {
        Ok(()) => Ok(
            super::screens::admin::list_actions::render_recording_rule_wizard_active_time_from_state(
                ctx,
                None,
            )
            .await?,
        ),
        Err(err) => {
            log::warn!(
                "Legacy recording rule wizard callback for user {} is stale: {}",
                ctx.user_id,
                err
            );
            let mut view =
                super::screens::admin::list_actions::render_recording_rule_wizard_start(ctx, room)
                    .await?;
            view.alert = Some("Сессия мастера устарела. Откройте мастер заново.".to_string());
            Ok(view)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn update_wizard_compat_selection(
    ctx: &RenderContext,
    room: i64,
    camera: i64,
    device: i64,
    mode: WizardTriggerMode,
    tail: u32,
    retention: u32,
    group: Option<i64>,
) -> anyhow::Result<()> {
    let Some(mut session) = ctx.config.sessions.get_mut(&ctx.user_id) else {
        return Err(anyhow::anyhow!("User session not found"));
    };
    let wizard = session
        .recording_rule_wizard
        .get_or_insert_with(|| crate::bot::recording_rule_wizard::RecordingRuleWizard::new(room));
    let _selection_changed = wizard.room_id != room
        || wizard.camera_id != Some(camera)
        || wizard.source_device_id != Some(device)
        || wizard.source_mode != Some(mode)
        || wizard.tail_seconds != Some(tail)
        || wizard.retention_days != Some(retention);
    {
        wizard.room_id = room;
        wizard.camera_id = Some(camera);
        wizard.source_device_id = Some(device);
        wizard.source_mode = Some(mode);
        wizard.tail_seconds = Some(tail);
        wizard.retention_days = Some(retention);
        if let Some(group) = group {
            if !wizard.group_ids.contains(&group) {
                wizard.group_ids.push(group);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "control_tests.rs"]
pub(crate) mod control_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::EnvPaths;
    use crate::{db, ha};
    use dashmap::DashMap;

    #[test]
    fn test_payload_integrity_and_size() {
        let payloads = [
            Payload::Control(ControlPayload::QuickAction {
                room: 1_000_000,
                device: 2_000_000,
                cmd: DeviceCmd::ShowChart { h: 168, o: -168 },
            }),
            Payload::Admin(AdminPayload::DeleteUser { id: 9_999_999_999 }),
            Payload::Admin(AdminPayload::ConfirmDeleteUser { id: 9_999_999_999 }),
            Payload::Admin(AdminPayload::ConfirmBackup),
            Payload::Admin(AdminPayload::CreateBackup),
            Payload::Admin(AdminPayload::RoomCameraDetail {
                room: 1_000_000,
                camera: 2_000_000,
            }),
            Payload::Admin(AdminPayload::RoomCameraClip {
                room: 1_000_000,
                camera: 2_000_000,
                seconds: 120,
            }),
            Payload::Admin(AdminPayload::RecordingRuleDetail {
                room: 1_000_000,
                rule: 2_000_000,
            }),
            Payload::Admin(AdminPayload::ToggleRecordingRuleDetail {
                room: 1_000_000,
                rule: 2_000_000,
            }),
            Payload::Admin(AdminPayload::PromptEditRecordingRule {
                room: 1_000_000,
                rule: 2_000_000,
            }),
            Payload::Admin(AdminPayload::RecordingRuleEditMenu {
                room: 1_000_000,
                rule: 2_000_000,
            }),
            Payload::Admin(AdminPayload::RecordingRuleEditSensors {
                room: 1_000_000,
                rule: 2_000_000,
            }),
            Payload::Admin(AdminPayload::RecordingRuleEditGroups {
                room: 1_000_000,
                rule: 2_000_000,
            }),
            Payload::Admin(AdminPayload::ToggleRecordingRuleEditGroupItem {
                room: 1_000_000,
                rule: 2_000_000,
                group: 3_000_000,
            }),
            Payload::Admin(AdminPayload::PromptEditRecordingRuleNumber {
                room: 1_000_000,
                rule: 2_000_000,
                field: RecordingRuleEditField::TailSeconds,
            }),
            Payload::Admin(AdminPayload::CycleRecordingRuleLogic {
                room: 1_000_000,
                rule: 2_000_000,
            }),
            Payload::Admin(AdminPayload::RecordingRuleEditSensorPage {
                room: 1_000_000,
                rule: 2_000_000,
                page: 12,
            }),
            Payload::Admin(AdminPayload::RecordingRuleEditPickSensor {
                room: 1_000_000,
                rule: 2_000_000,
                device: 3_000_000,
            }),
            Payload::Admin(AdminPayload::RecordingRuleEditPickSensorOperator {
                room: 1_000_000,
                rule: 2_000_000,
                device: 3_000_000,
                operator: db::camera_recording_rules::ConditionOperator::Above,
            }),
            Payload::Admin(AdminPayload::DeleteRecordingRuleCondition {
                room: 1_000_000,
                rule: 2_000_000,
                condition: 4_000_000,
            }),
            Payload::Admin(AdminPayload::ToggleRecordingRuleNotify {
                room: 1_000_000,
                rule: 2_000_000,
            }),
            Payload::Admin(AdminPayload::DuplicateRecordingRule {
                room: 1_000_000,
                rule: 2_000_000,
            }),
            Payload::Admin(AdminPayload::TestRecordingRule {
                room: 1_000_000,
                rule: 2_000_000,
            }),
            Payload::Admin(AdminPayload::ToggleRecordingRuleNoise {
                room: 1_000_000,
                rule: 2_000_000,
            }),
            Payload::Admin(AdminPayload::ToggleRecordingRulePreRoll {
                room: 1_000_000,
                rule: 2_000_000,
            }),
            Payload::Camera(CameraPayload::StopRecording {
                camera: 1_000_000,
                session: 2_000_000,
            }),
            Payload::Admin(AdminPayload::CameraHealth {
                room: 1_000_000,
                camera: 2_000_000,
            }),
            Payload::Admin(AdminPayload::CheckCameraHealth {
                room: 1_000_000,
                camera: 2_000_000,
            }),
            Payload::Admin(AdminPayload::ActivityLog {
                filter: ActivityLogFilter::Recording,
            }),
            Payload::Admin(AdminPayload::RecordingRuleGroups),
            Payload::Admin(AdminPayload::RecordingRuleGroupsForRoom { room: 1_000_000 }),
            Payload::Admin(AdminPayload::RecordingRuleGroupDetail { group: 3_000_000 }),
            Payload::Admin(AdminPayload::RecordingRuleGroupDetailForRoom {
                room: 1_000_000,
                group: 3_000_000,
            }),
            Payload::Admin(AdminPayload::RecordingRuleGroupRules {
                group: 3_000_000,
                page: 12,
                filter: RecordingRuleGroupRulesFilter::Selected,
            }),
            Payload::Admin(AdminPayload::RecordingRuleGroupRulesForRoom {
                room: 1_000_000,
                group: 3_000_000,
                page: 12,
                filter: RecordingRuleGroupRulesFilter::Unselected,
            }),
            Payload::Admin(AdminPayload::PromptCreateRecordingRuleGroup),
            Payload::Admin(AdminPayload::PromptCreateRecordingRuleGroupForRoom { room: 1_000_000 }),
            Payload::Admin(AdminPayload::PromptCreateRecordingRuleGroupForWizard),
            Payload::Admin(AdminPayload::PromptCreateRecordingRuleGroupForEdit {
                room: 1_000_000,
                rule: 2_000_000,
            }),
            Payload::Admin(AdminPayload::PromptRenameRecordingRuleGroup { group: 3_000_000 }),
            Payload::Admin(AdminPayload::PromptRenameRecordingRuleGroupForRoom {
                room: 1_000_000,
                group: 3_000_000,
            }),
            Payload::Admin(AdminPayload::ToggleRecordingRuleGroup { group: 3_000_000 }),
            Payload::Admin(AdminPayload::ToggleRecordingRuleGroupForRoom {
                room: 1_000_000,
                group: 3_000_000,
            }),
            Payload::Admin(AdminPayload::ToggleRecordingRuleGroupDetail { group: 3_000_000 }),
            Payload::Admin(AdminPayload::ToggleRecordingRuleGroupDetailForRoom {
                room: 1_000_000,
                group: 3_000_000,
            }),
            Payload::Admin(AdminPayload::ConfirmDeleteRecordingRuleGroup { group: 3_000_000 }),
            Payload::Admin(AdminPayload::ConfirmDeleteRecordingRuleGroupForRoom {
                room: 1_000_000,
                group: 3_000_000,
            }),
            Payload::Admin(AdminPayload::DeleteRecordingRuleGroup { group: 3_000_000 }),
            Payload::Admin(AdminPayload::DeleteRecordingRuleGroupForRoom {
                room: 1_000_000,
                group: 3_000_000,
            }),
            Payload::Admin(AdminPayload::ToggleRecordingRuleGroupRule {
                group: 3_000_000,
                rule: 2_000_000,
                page: 12,
                filter: RecordingRuleGroupRulesFilter::Selected,
            }),
            Payload::Admin(AdminPayload::ToggleRecordingRuleGroupRuleForRoom {
                room: 1_000_000,
                group: 3_000_000,
                rule: 2_000_000,
                page: 12,
                filter: RecordingRuleGroupRulesFilter::Unselected,
            }),
            Payload::Admin(AdminPayload::ToggleRuleGroupItem {
                room: 1_000_000,
                rule: 2_000_000,
                group: 3_000_000,
            }),
            Payload::Admin(AdminPayload::ToggleUserVoice { id: 9_999_999_999 }),
            Payload::Admin(AdminPayload::ToggleUserQuietHours { id: 9_999_999_999 }),
            Payload::Admin(AdminPayload::CycleUserVoiceEngine { id: 9_999_999_999 }),
            Payload::Admin(AdminPayload::EnsureDefaultRuleGroups),
            Payload::Admin(AdminPayload::EnsureDefaultRuleGroupsForRoom { room: 1_000_000 }),
            Payload::Admin(AdminPayload::EnsureDefaultRuleGroupsForWizard),
            Payload::Admin(AdminPayload::EnsureDefaultRuleGroupsForEdit {
                room: 1_000_000,
                rule: 2_000_000,
            }),
            Payload::Admin(AdminPayload::StartRecordingRuleWizard { room: 1_000_000 }),
            Payload::Admin(AdminPayload::WizardPickCamera {
                room: 1_000_000,
                camera: 2_000_000,
            }),
            Payload::Admin(AdminPayload::WizardPickEntity {
                room: 1_000_000,
                camera: 2_000_000,
                device: 3_000_000,
            }),
            Payload::Admin(AdminPayload::WizardPickMode {
                room: 1_000_000,
                camera: 2_000_000,
                device: 3_000_000,
                mode: WizardTriggerMode::OpenAndClose,
            }),
            Payload::Admin(AdminPayload::WizardCreateRule {
                room: 1_000_000,
                camera: 2_000_000,
                device: 3_000_000,
                mode: WizardTriggerMode::OpenAndClose,
                tail: 300,
                retention: 90,
                group: Some(4_000_000),
            }),
            Payload::Admin(AdminPayload::WizardGroups),
            Payload::Admin(AdminPayload::WizardCancel),
        ];

        for original in payloads {
            let encoded = original.to_string();
            let len = encoded.len();

            assert!(len > 0, "Encoded string should not be empty");
            assert!(
                len <= 64,
                "🛑 Payload overflow: {} bytes used. Max is 64.",
                len
            );

            let restored = Payload::from_string(&encoded)
                .expect("Failed to decode payload from Base64/Binary");

            assert_eq!(
                restored, original,
                "Data corruption: restored payload differs from original"
            );
        }
    }

    #[test]
    fn legacy_admin_list_actions_payload_still_decodes() {
        let restored =
            Payload::from_string("BAA").expect("legacy admin list actions payload should decode");

        assert_eq!(restored, Payload::Admin(AdminPayload::ListActions));
    }

    #[test]
    fn all_router_payload_paths_roundtrip_and_fit_callback_limit() {
        let payloads = all_router_payload_samples();
        assert!(
            payloads.len() >= 100,
            "router payload sample list is unexpectedly small"
        );

        for original in payloads {
            let route = payload_route_name(&original);
            let encoded = original.to_string();

            assert!(!encoded.is_empty(), "{} encoded payload is empty", route);
            assert!(
                encoded.len() <= 64,
                "{} payload overflow: {} bytes used. Max is 64. Payload: {:?}",
                route,
                encoded.len(),
                original
            );

            let restored = Payload::from_string(&encoded)
                .unwrap_or_else(|error| panic!("{} failed to decode: {}", route, error));

            assert_eq!(
                restored, original,
                "{} payload roundtrip changed the route",
                route
            );
        }
    }

    fn all_router_payload_samples() -> Vec<Payload> {
        let mut payloads = vec![
            Payload::Home,
            Payload::TextPage {
                screen: i64::MAX,
                page: u16::MAX,
            },
            Payload::InDev,
            Payload::Command(CommandPayload::Confirm { id: 1 }),
            Payload::Command(CommandPayload::Cancel { id: 1 }),
            Payload::Command(CommandPayload::Choice { id: 1, page: 0 }),
            Payload::Command(CommandPayload::Choose { id: 1, target: 2 }),
            Payload::Command(CommandPayload::CancelChoice { id: 1 }),
            Payload::Command(CommandPayload::Result { id: 1 }),
            Payload::Command(CommandPayload::ConfirmReviewed {
                id: i64::MAX,
                scope: [u8::MAX; 16],
            }),
        ];

        payloads.push(Payload::Help);
        payloads.extend(
            super::super::help::Topic::ALL
                .into_iter()
                .map(Payload::HelpTopic),
        );
        payloads.extend(control_payload_samples().into_iter().map(Payload::Control));
        payloads.extend(
            settings_payload_samples()
                .into_iter()
                .map(Payload::Settings),
        );
        payloads.extend(
            settings_payload_samples()
                .into_iter()
                .map(Payload::AdminSettings),
        );
        payloads.extend(camera_payload_samples().into_iter().map(Payload::Camera));
        payloads.extend(admin_payload_samples().into_iter().map(Payload::Admin));
        payloads
    }

    fn control_payload_samples() -> Vec<ControlPayload> {
        vec![
            ControlPayload::ReviewAction { id: i64::MAX },
            ControlPayload::ConfirmAction { id: i64::MAX },
            ControlPayload::CancelAction { id: i64::MAX },
            ControlPayload::RoomsPage { page: u16::MAX },
            ControlPayload::RoomPage {
                room: i64::MAX,
                page: u16::MAX,
            },
            ControlPayload::ActionGroupsPage { page: u16::MAX },
            ControlPayload::ListRooms,
            ControlPayload::RoomDetail { room: 1 },
            ControlPayload::DeviceControl { room: 1, device: 2 },
            ControlPayload::QuickAction {
                room: 1,
                device: 2,
                cmd: DeviceCmd::Toggle,
            },
            ControlPayload::QuickAction {
                room: 1,
                device: 2,
                cmd: DeviceCmd::TurnOn,
            },
            ControlPayload::QuickAction {
                room: 1,
                device: 2,
                cmd: DeviceCmd::TurnOff,
            },
            ControlPayload::QuickAction {
                room: 1,
                device: 2,
                cmd: DeviceCmd::SetLevel(42),
            },
            ControlPayload::QuickAction {
                room: 1,
                device: 2,
                cmd: DeviceCmd::SetTemp(21.5),
            },
            ControlPayload::QuickAction {
                room: 1,
                device: 2,
                cmd: DeviceCmd::AdjustTemp(-1),
            },
            ControlPayload::QuickAction {
                room: 1,
                device: 2,
                cmd: DeviceCmd::ShowChart { h: 168, o: -24 },
            },
            ControlPayload::QuickAction {
                room: 1,
                device: 2,
                cmd: DeviceCmd::EnterManualInput,
            },
            ControlPayload::ActionGroups,
            ControlPayload::ActionGroupDetail { group: 3 },
            ControlPayload::ExecuteActionGroup {
                group: 3,
                command: db::action_groups::ActionGroupCommand::Toggle,
            },
            ControlPayload::ExecuteActionGroup {
                group: 3,
                command: db::action_groups::ActionGroupCommand::TurnOn,
            },
            ControlPayload::HaNativeActionDetail { action: 4 },
            ControlPayload::ExecuteHaNativeAction { action: 4 },
        ]
    }

    fn settings_payload_samples() -> Vec<SettingsPayload> {
        vec![
            SettingsPayload::RoomsPage { page: u16::MAX },
            SettingsPayload::RoomPage {
                room: i64::MAX,
                page: u16::MAX,
            },
            SettingsPayload::ListRooms,
            SettingsPayload::RoomDetail { room: 1 },
            SettingsPayload::DeviceDetail { room: 1, device: 2 },
            SettingsPayload::ToggleNotify { room: 1, device: 2 },
            SettingsPayload::ToggleHide { room: 1, device: 2 },
            SettingsPayload::EditName { room: 1, device: 2 },
            SettingsPayload::StateAliases { room: 1, device: 2 },
            SettingsPayload::EditStateAlias {
                room: 1,
                device: 2,
                state: "on".to_string(),
            },
            SettingsPayload::ResetStateAlias {
                room: 1,
                device: 2,
                state: "off".to_string(),
            },
            SettingsPayload::ToggleStateInversion { room: 1, device: 2 },
            SettingsPayload::ToggleCritical { room: 1, device: 2 },
            SettingsPayload::StateAliasEditContext {
                room: i64::MAX,
                device: i64::MAX,
                context: i64::MAX,
            },
            SettingsPayload::StateAliasResetContext {
                room: i64::MAX,
                device: i64::MAX,
                context: i64::MAX,
            },
        ]
    }

    fn camera_payload_samples() -> Vec<CameraPayload> {
        vec![
            CameraPayload::RecordingArchiveFilters { camera: i64::MAX },
            CameraPayload::RecordingArchiveRules {
                camera: i64::MAX,
                page: u16::MAX,
            },
            CameraPayload::RecordingArchiveRule {
                camera: i64::MAX,
                rule: i64::MAX,
                page: u16::MAX,
            },
            CameraPayload::CameraDetails { id: i64::MAX },
            CameraPayload::RecordingArchivePage {
                camera: i64::MAX,
                filter: "rule:9223372036854775807".into(),
                page: u16::MAX,
            },
            CameraPayload::ListCamerasPage { page: u16::MAX },
            CameraPayload::RecordingGroupModesPage { page: u16::MAX },
            CameraPayload::ListCameras,
            CameraPayload::CameraDetail { id: 1 },
            CameraPayload::Snapshot { id: 1 },
            CameraPayload::Clip { id: 1, seconds: 10 },
            CameraPayload::RecordingArchive { camera: 1 },
            CameraPayload::RecordingArchiveFiltered {
                camera: 1,
                filter: "today".to_string(),
            },
            CameraPayload::RecordingSession {
                camera: 1,
                session: 2,
            },
            CameraPayload::SendRecordingSegment {
                camera: 1,
                session: 2,
                segment: 3,
            },
            CameraPayload::SendRecordingAll {
                camera: 1,
                session: 2,
            },
            CameraPayload::ConfirmDeleteRecording {
                camera: 1,
                session: 2,
            },
            CameraPayload::DeleteRecording {
                camera: 1,
                session: 2,
            },
            CameraPayload::ToggleRecordingPin {
                camera: 1,
                session: 2,
            },
            CameraPayload::StopRecording {
                camera: 1,
                session: 2,
            },
            CameraPayload::RecordingGroupModes,
            CameraPayload::RecordingGroupModeDetail { group: 3 },
            CameraPayload::ToggleRecordingGroupMode { group: 3 },
        ]
    }

    fn admin_payload_samples() -> Vec<AdminPayload> {
        let mut payloads = vec![
            AdminPayload::ListUsersPage { page: u16::MAX },
            AdminPayload::EditUserAlias { id: u64::MAX },
            AdminPayload::ActionGroupsPage { page: u16::MAX },
            AdminPayload::RoomCamerasPage {
                room: i64::MAX,
                page: u16::MAX,
            },
            AdminPayload::ListActions,
            AdminPayload::ListUsers,
            AdminPayload::Status,
            AdminPayload::ConfirmBackup,
            AdminPayload::CreateBackup,
            AdminPayload::PromptAddUser,
            AdminPayload::PromptDeleteUser,
            AdminPayload::AddUser { id: 9 },
            AdminPayload::CameraRooms,
            AdminPayload::RoomCameras { room: 1 },
            AdminPayload::RoomCameraDetail { room: 1, camera: 2 },
            AdminPayload::SetCameraManualArchive {
                room: 1,
                camera: 2,
                enabled: true,
            },
            AdminPayload::RoomCameraSnapshot { room: 1, camera: 2 },
            AdminPayload::RoomCameraClip {
                room: 1,
                camera: 2,
                seconds: 10,
            },
            AdminPayload::PromptAddCamera { room: 1 },
            AdminPayload::ConfirmDeleteCamera { room: 1, camera: 2 },
            AdminPayload::DeleteCamera { room: 1, camera: 2 },
            AdminPayload::RecordingRules { room: 1 },
            AdminPayload::PromptAddRecordingRule { room: 1 },
            AdminPayload::ToggleRecordingRule { room: 1, rule: 2 },
            AdminPayload::ConfirmDeleteRecordingRule { room: 1, rule: 2 },
            AdminPayload::DeleteRecordingRule { room: 1, rule: 2 },
            AdminPayload::CycleRecordingDefaultRetention { room: 1 },
            AdminPayload::CycleRecordingStorageQuota { room: 1 },
            AdminPayload::UiBackground,
            AdminPayload::SetUiBackgroundCamera { camera: None },
            AdminPayload::SetUiBackgroundCamera { camera: Some(2) },
            AdminPayload::CycleUiBackgroundInterval,
            AdminPayload::SetUiBackgroundRtspFallback {
                camera: 2,
                enabled: true,
            },
            AdminPayload::UserProfile { id: 9 },
            AdminPayload::CycleUserRole { id: 9 },
            AdminPayload::CycleUserLanguage { id: 9 },
            AdminPayload::ResetUserAccess { id: 9 },
            AdminPayload::UserRooms { id: 9 },
            AdminPayload::ToggleUserRoomAccess { id: 9, room: 1 },
            AdminPayload::UserRoomDevices { id: 9, room: 1 },
            AdminPayload::ToggleUserDeviceAccess {
                id: 9,
                room: 1,
                device: 2,
            },
            AdminPayload::ToggleUserDeviceNotify {
                id: 9,
                room: 1,
                device: 2,
            },
            AdminPayload::ConfirmDeleteUser { id: 9 },
            AdminPayload::DeleteUser { id: 9 },
            AdminPayload::RecordingRuleDetail { room: 1, rule: 2 },
            AdminPayload::ToggleRecordingRuleDetail { room: 1, rule: 2 },
            AdminPayload::PromptEditRecordingRule { room: 1, rule: 2 },
            AdminPayload::ToggleRecordingRuleNotify { room: 1, rule: 2 },
            AdminPayload::DuplicateRecordingRule { room: 1, rule: 2 },
            AdminPayload::TestRecordingRule { room: 1, rule: 2 },
            AdminPayload::ToggleRecordingRuleNoise { room: 1, rule: 2 },
            AdminPayload::ToggleRecordingRulePreRoll { room: 1, rule: 2 },
            AdminPayload::CameraHealth { room: 1, camera: 2 },
            AdminPayload::CheckCameraHealth { room: 1, camera: 2 },
            AdminPayload::RecordingRuleGroups,
            AdminPayload::RecordingRuleGroupsForRoom { room: 1 },
            AdminPayload::RecordingRuleGroupDetail { group: 3 },
            AdminPayload::RecordingRuleGroupDetailForRoom { room: 1, group: 3 },
            AdminPayload::RecordingRuleGroupRules {
                group: 3,
                page: 1,
                filter: RecordingRuleGroupRulesFilter::All,
            },
            AdminPayload::RecordingRuleGroupRulesForRoom {
                room: 1,
                group: 3,
                page: 1,
                filter: RecordingRuleGroupRulesFilter::Selected,
            },
            AdminPayload::PromptCreateRecordingRuleGroup,
            AdminPayload::PromptCreateRecordingRuleGroupForRoom { room: 1 },
            AdminPayload::PromptCreateRecordingRuleGroupForWizard,
            AdminPayload::PromptCreateRecordingRuleGroupForEdit { room: 1, rule: 2 },
            AdminPayload::PromptRenameRecordingRuleGroup { group: 3 },
            AdminPayload::PromptRenameRecordingRuleGroupForRoom { room: 1, group: 3 },
            AdminPayload::ToggleRecordingRuleGroup { group: 3 },
            AdminPayload::ToggleRecordingRuleGroupForRoom { room: 1, group: 3 },
            AdminPayload::ToggleRecordingRuleGroupDetail { group: 3 },
            AdminPayload::ToggleRecordingRuleGroupDetailForRoom { room: 1, group: 3 },
            AdminPayload::CycleRecordingRuleGroupAccess { group: 3 },
            AdminPayload::CycleRecordingRuleGroupAccessForRoom { room: 1, group: 3 },
            AdminPayload::ConfirmDeleteRecordingRuleGroup { group: 3 },
            AdminPayload::ConfirmDeleteRecordingRuleGroupForRoom { room: 1, group: 3 },
            AdminPayload::DeleteRecordingRuleGroup { group: 3 },
            AdminPayload::DeleteRecordingRuleGroupForRoom { room: 1, group: 3 },
            AdminPayload::ToggleRecordingRuleGroupRule {
                group: 3,
                rule: 2,
                page: 1,
                filter: RecordingRuleGroupRulesFilter::All,
            },
            AdminPayload::ToggleRecordingRuleGroupRuleForRoom {
                room: 1,
                group: 3,
                rule: 2,
                page: 1,
                filter: RecordingRuleGroupRulesFilter::Unselected,
            },
            AdminPayload::ToggleRuleGroupItem {
                room: 1,
                rule: 2,
                group: 3,
            },
            AdminPayload::EnsureDefaultRuleGroups,
            AdminPayload::EnsureDefaultRuleGroupsForRoom { room: 1 },
            AdminPayload::EnsureDefaultRuleGroupsForWizard,
            AdminPayload::EnsureDefaultRuleGroupsForEdit { room: 1, rule: 2 },
            AdminPayload::ToggleUserVoice { id: 9 },
            AdminPayload::ToggleUserQuietHours { id: 9 },
            AdminPayload::CycleUserVoiceEngine { id: 9 },
            AdminPayload::StartRecordingRuleWizard { room: 1 },
            AdminPayload::WizardPickCamera { room: 1, camera: 2 },
            AdminPayload::WizardSourcePage { page: 1 },
            AdminPayload::WizardPickEntity {
                room: 1,
                camera: 2,
                device: 3,
            },
            AdminPayload::WizardPickTail {
                room: 1,
                camera: 2,
                device: 3,
                mode: WizardTriggerMode::OpenAndClose,
                tail: 30,
            },
            AdminPayload::WizardPickRetention {
                room: 1,
                camera: 2,
                device: 3,
                mode: WizardTriggerMode::OpenAndClose,
                tail: 30,
                retention: 14,
            },
            AdminPayload::WizardPickGroup {
                room: 1,
                camera: 2,
                device: 3,
                mode: WizardTriggerMode::OpenAndClose,
                tail: 30,
                retention: 14,
                group: None,
            },
            AdminPayload::WizardPickGroup {
                room: 1,
                camera: 2,
                device: 3,
                mode: WizardTriggerMode::OpenAndClose,
                tail: 30,
                retention: 14,
                group: Some(4),
            },
            AdminPayload::WizardCreateRule {
                room: 1,
                camera: 2,
                device: 3,
                mode: WizardTriggerMode::OpenAndClose,
                tail: 30,
                retention: 14,
                group: Some(4),
            },
            AdminPayload::WizardAdvancedText {
                room: 1,
                camera: 2,
                device: 3,
                mode: WizardTriggerMode::OpenAndClose,
                tail: 30,
                retention: 14,
                group: Some(4),
            },
            AdminPayload::WizardConditions,
            AdminPayload::WizardAddCondition,
            AdminPayload::WizardConditionEntityPage { page: 1 },
            AdminPayload::WizardPickConditionEntity { device: 3 },
            AdminPayload::WizardRemoveCondition { index: 1 },
            AdminPayload::WizardToggleLogic,
            AdminPayload::WizardNextTail,
            AdminPayload::WizardPickWizardTail { tail: 30 },
            AdminPayload::WizardPickWizardRetention { retention: 14 },
            AdminPayload::WizardActiveTime,
            AdminPayload::WizardPromptActiveTimeCustom,
            AdminPayload::WizardToggleGroup { group: 4 },
            AdminPayload::WizardConfirmGroups,
            AdminPayload::WizardCreateCurrentRule,
            AdminPayload::WizardAdvancedCurrentText,
            AdminPayload::RecordingRuleEditMenu { room: 1, rule: 2 },
            AdminPayload::RecordingRuleEditActiveTime { room: 1, rule: 2 },
            AdminPayload::PromptRecordingRuleActiveTimeCustom { room: 1, rule: 2 },
            AdminPayload::RecordingRuleActiveDays { room: 1, rule: 2 },
            AdminPayload::ToggleRecordingRuleActiveDay {
                room: 1,
                rule: 2,
                day: 1,
            },
            AdminPayload::RecordingRuleEditSensors { room: 1, rule: 2 },
            AdminPayload::PromptEditRecordingRuleNumber {
                room: 1,
                rule: 2,
                field: RecordingRuleEditField::TailSeconds,
            },
            AdminPayload::CycleRecordingRuleLogic { room: 1, rule: 2 },
            AdminPayload::RecordingRuleEditSensorPage {
                room: 1,
                rule: 2,
                page: 1,
            },
            AdminPayload::RecordingRuleEditPickSensor {
                room: 1,
                rule: 2,
                device: 3,
            },
            AdminPayload::DeleteRecordingRuleCondition {
                room: 1,
                rule: 2,
                condition: 4,
            },
            AdminPayload::WizardGroups,
            AdminPayload::WizardCancel,
            AdminPayload::RecordingRuleEditGroups { room: 1, rule: 2 },
            AdminPayload::ToggleRecordingRuleEditGroupItem {
                room: 1,
                rule: 2,
                group: 3,
            },
            AdminPayload::ActionGroups,
            AdminPayload::ActionGroupDetail { group: 3 },
            AdminPayload::PromptCreateActionGroup,
            AdminPayload::PromptRenameActionGroup { group: 3 },
            AdminPayload::ConfirmDeleteActionGroup { group: 3 },
            AdminPayload::DeleteActionGroup { group: 3 },
            AdminPayload::ActionGroupItems {
                group: 3,
                page: 1,
                filter: db::action_groups::ActionGroupItemsFilter::All,
            },
            AdminPayload::ToggleActionGroupItem {
                group: 3,
                device: 4,
                page: 1,
                filter: db::action_groups::ActionGroupItemsFilter::Selected,
            },
            AdminPayload::ToggleActionGroupAccess { group: 3 },
            AdminPayload::ToggleActionGroupEnabled { group: 3 },
            AdminPayload::ExecuteActionGroup {
                group: 3,
                command: db::action_groups::ActionGroupCommand::TurnOff,
            },
            AdminPayload::HaNativeActionDetail { action: 4 },
            AdminPayload::ToggleHaNativeActionAccess { action: 4 },
            AdminPayload::ToggleHaNativeActionEnabled { action: 4 },
            AdminPayload::PromptHaNativeActionAlias { action: 4 },
            AdminPayload::ResetHaNativeActionAlias { action: 4 },
            AdminPayload::ExecuteHaNativeAction { action: 4 },
            AdminPayload::ActionSchedules {
                target: db::action_groups::ActionTargetRef::BotGroup(3),
            },
            AdminPayload::ActionScheduleDetail {
                target: db::action_groups::ActionTargetRef::BotGroup(3),
                schedule: 5,
            },
            AdminPayload::PromptCreateActionScheduleTime {
                target: db::action_groups::ActionTargetRef::BotGroup(3),
                command: db::action_groups::ActionScheduleCommand::TurnOn,
            },
            AdminPayload::PromptEditActionScheduleTime {
                target: db::action_groups::ActionTargetRef::BotGroup(3),
                schedule: 5,
            },
            AdminPayload::ToggleActionScheduleDay {
                target: db::action_groups::ActionTargetRef::HaNative(4),
                schedule: 5,
                day: 6,
            },
            AdminPayload::CycleActionScheduleCommand {
                target: db::action_groups::ActionTargetRef::BotGroup(3),
                schedule: 5,
            },
            AdminPayload::ToggleActionScheduleEnabled {
                target: db::action_groups::ActionTargetRef::BotGroup(3),
                schedule: 5,
            },
            AdminPayload::ConfirmDeleteActionSchedule {
                target: db::action_groups::ActionTargetRef::HaNative(4),
                schedule: 5,
            },
            AdminPayload::DeleteActionSchedule {
                target: db::action_groups::ActionTargetRef::HaNative(4),
                schedule: 5,
            },
        ];

        payloads.extend(
            activity_log_filter_samples()
                .into_iter()
                .map(|filter| AdminPayload::ActivityLog { filter }),
        );
        payloads.extend(wizard_mode_samples().into_iter().map(|mode| {
            AdminPayload::WizardPickMode {
                room: 1,
                camera: 2,
                device: 3,
                mode,
            }
        }));
        payloads.extend(
            recording_rule_edit_field_samples()
                .into_iter()
                .map(|field| AdminPayload::PromptEditRecordingRuleNumber {
                    room: 1,
                    rule: 2,
                    field,
                }),
        );
        payloads.extend(active_time_preset_samples().into_iter().flat_map(|preset| {
            [
                AdminPayload::SetRecordingRuleActiveTimePreset {
                    room: 1,
                    rule: 2,
                    preset,
                },
                AdminPayload::WizardPickActiveTimePreset { preset },
            ]
        }));
        payloads.extend(
            condition_operator_samples()
                .into_iter()
                .map(|operator| AdminPayload::WizardPickConditionOperator { operator }),
        );
        payloads.extend(condition_operator_samples().into_iter().map(|operator| {
            AdminPayload::RecordingRuleEditPickSensorOperator {
                room: 1,
                rule: 2,
                device: 3,
                operator,
            }
        }));

        payloads
    }

    fn wizard_mode_samples() -> Vec<WizardTriggerMode> {
        vec![
            WizardTriggerMode::OpenAndClose,
            WizardTriggerMode::OpenOnly,
            WizardTriggerMode::CloseOnly,
            WizardTriggerMode::Detected,
            WizardTriggerMode::Cleared,
            WizardTriggerMode::DetectedAndCleared,
            WizardTriggerMode::TurnedOn,
            WizardTriggerMode::TurnedOff,
            WizardTriggerMode::TurnedOnAndOff,
            WizardTriggerMode::AnyChange,
            WizardTriggerMode::NumericAbove,
            WizardTriggerMode::NumericBelow,
        ]
    }

    fn condition_operator_samples() -> Vec<db::camera_recording_rules::ConditionOperator> {
        vec![
            db::camera_recording_rules::ConditionOperator::ChangedTo,
            db::camera_recording_rules::ConditionOperator::ChangedFromTo,
            db::camera_recording_rules::ConditionOperator::Is,
            db::camera_recording_rules::ConditionOperator::IsNot,
            db::camera_recording_rules::ConditionOperator::Contains,
            db::camera_recording_rules::ConditionOperator::Above,
            db::camera_recording_rules::ConditionOperator::Below,
        ]
    }

    fn recording_rule_edit_field_samples() -> Vec<RecordingRuleEditField> {
        vec![
            RecordingRuleEditField::TailSeconds,
            RecordingRuleEditField::MaxSegmentSeconds,
            RecordingRuleEditField::CooldownSeconds,
            RecordingRuleEditField::RetentionDays,
        ]
    }

    fn active_time_preset_samples() -> Vec<RecordingRuleActiveTimePreset> {
        vec![
            RecordingRuleActiveTimePreset::Always,
            RecordingRuleActiveTimePreset::Night,
            RecordingRuleActiveTimePreset::Day,
        ]
    }

    fn activity_log_filter_samples() -> Vec<ActivityLogFilter> {
        vec![
            ActivityLogFilter::All,
            ActivityLogFilter::Errors,
            ActivityLogFilter::Cameras,
            ActivityLogFilter::Devices,
            ActivityLogFilter::Recording,
        ]
    }

    fn payload_route_name(payload: &Payload) -> &'static str {
        match payload {
            Payload::TextPage { .. } => "Payload::TextPage",
            Payload::Help => "Payload::Help",
            Payload::HelpTopic(_) => "Payload::HelpTopic",
            Payload::Schedule(_) => "Payload::Schedule",
            Payload::GroupDevices { .. } => "Payload::GroupDevices",
            Payload::Personal(_) => "Payload::Personal",
            Payload::TemperatureInput { .. } => "Payload::TemperatureInput",
            Payload::DeviceDetails { .. } => "Payload::DeviceDetails",
            Payload::Home => "Payload::Home",
            Payload::Control(payload) => control_route_name(payload),
            Payload::Settings(payload) => settings_route_name(payload),
            Payload::Camera(payload) => camera_route_name(payload),
            Payload::Admin(payload) => admin_route_name(payload),
            Payload::InDev => "Payload::InDev",
            Payload::Command(payload) => command_route_name(payload),
            Payload::AdminSettings(payload) => settings_route_name(payload),
        }
    }

    fn command_route_name(payload: &CommandPayload) -> &'static str {
        match payload {
            CommandPayload::Confirm { .. } => "CommandPayload::Confirm",
            CommandPayload::ConfirmReviewed { .. } => "CommandPayload::ConfirmReviewed",
            CommandPayload::Cancel { .. } => "CommandPayload::Cancel",
            CommandPayload::Choice { .. } => "CommandPayload::Choice",
            CommandPayload::Choose { .. } => "CommandPayload::Choose",
            CommandPayload::CancelChoice { .. } => "CommandPayload::CancelChoice",
            CommandPayload::Result { .. } => "CommandPayload::Result",
        }
    }

    fn control_route_name(payload: &ControlPayload) -> &'static str {
        match payload {
            ControlPayload::ReviewAction { .. } => "ControlPayload::ReviewAction",
            ControlPayload::ConfirmAction { .. } => "ControlPayload::ConfirmAction",
            ControlPayload::CancelAction { .. } => "ControlPayload::CancelAction",
            ControlPayload::RoomsPage { .. } => "ControlPayload::RoomsPage",
            ControlPayload::RoomPage { .. } => "ControlPayload::RoomPage",
            ControlPayload::ActionGroupsPage { .. } => "ControlPayload::ActionGroupsPage",
            ControlPayload::ListRooms => "ControlPayload::ListRooms",
            ControlPayload::RoomDetail { .. } => "ControlPayload::RoomDetail",
            ControlPayload::DeviceControl { .. } => "ControlPayload::DeviceControl",
            ControlPayload::QuickAction { .. } => "ControlPayload::QuickAction",
            ControlPayload::ActionGroups => "ControlPayload::ActionGroups",
            ControlPayload::ActionGroupDetail { .. } => "ControlPayload::ActionGroupDetail",
            ControlPayload::ExecuteActionGroup { .. } => "ControlPayload::ExecuteActionGroup",
            ControlPayload::HaNativeActionDetail { .. } => "ControlPayload::HaNativeActionDetail",
            ControlPayload::ExecuteHaNativeAction { .. } => "ControlPayload::ExecuteHaNativeAction",
        }
    }

    fn settings_route_name(payload: &SettingsPayload) -> &'static str {
        match payload {
            SettingsPayload::RoomsPage { .. } => "SettingsPayload::RoomsPage",
            SettingsPayload::RoomPage { .. } => "SettingsPayload::RoomPage",
            SettingsPayload::ListRooms => "SettingsPayload::ListRooms",
            SettingsPayload::RoomDetail { .. } => "SettingsPayload::RoomDetail",
            SettingsPayload::DeviceDetail { .. } => "SettingsPayload::DeviceDetail",
            SettingsPayload::ToggleNotify { .. } => "SettingsPayload::ToggleNotify",
            SettingsPayload::ToggleHide { .. } => "SettingsPayload::ToggleHide",
            SettingsPayload::EditName { .. } => "SettingsPayload::EditName",
            SettingsPayload::StateAliases { .. } => "SettingsPayload::StateAliases",
            SettingsPayload::EditStateAlias { .. } => "SettingsPayload::EditStateAlias",
            SettingsPayload::StateAliasEditContext { .. } => {
                "SettingsPayload::StateAliasEditContext"
            }
            SettingsPayload::StateAliasResetContext { .. } => {
                "SettingsPayload::StateAliasResetContext"
            }
            SettingsPayload::ResetStateAlias { .. } => "SettingsPayload::ResetStateAlias",
            SettingsPayload::ToggleStateInversion { .. } => "SettingsPayload::ToggleStateInversion",
            SettingsPayload::ToggleCritical { .. } => "SettingsPayload::ToggleCritical",
        }
    }

    fn camera_route_name(payload: &CameraPayload) -> &'static str {
        match payload {
            CameraPayload::RecordingArchiveFilters { .. } => {
                "CameraPayload::RecordingArchiveFilters"
            }
            CameraPayload::RecordingArchiveRules { .. } => "CameraPayload::RecordingArchiveRules",
            CameraPayload::RecordingArchiveRule { .. } => "CameraPayload::RecordingArchiveRule",
            CameraPayload::CameraDetails { .. } => "CameraPayload::CameraDetails",
            CameraPayload::RecordingArchivePage { .. } => "CameraPayload::RecordingArchivePage",
            CameraPayload::ListCamerasPage { .. } => "CameraPayload::ListCamerasPage",
            CameraPayload::RecordingGroupModesPage { .. } => {
                "CameraPayload::RecordingGroupModesPage"
            }
            CameraPayload::ListCameras => "CameraPayload::ListCameras",
            CameraPayload::CameraDetail { .. } => "CameraPayload::CameraDetail",
            CameraPayload::Snapshot { .. } => "CameraPayload::Snapshot",
            CameraPayload::Clip { .. } => "CameraPayload::Clip",
            CameraPayload::RecordingArchive { .. } => "CameraPayload::RecordingArchive",
            CameraPayload::RecordingArchiveFiltered { .. } => {
                "CameraPayload::RecordingArchiveFiltered"
            }
            CameraPayload::RecordingSession { .. } => "CameraPayload::RecordingSession",
            CameraPayload::SendRecordingSegment { .. } => "CameraPayload::SendRecordingSegment",
            CameraPayload::SendRecordingAll { .. } => "CameraPayload::SendRecordingAll",
            CameraPayload::ConfirmDeleteRecording { .. } => "CameraPayload::ConfirmDeleteRecording",
            CameraPayload::DeleteRecording { .. } => "CameraPayload::DeleteRecording",
            CameraPayload::ToggleRecordingPin { .. } => "CameraPayload::ToggleRecordingPin",
            CameraPayload::StopRecording { .. } => "CameraPayload::StopRecording",
            CameraPayload::RecordingGroupModes => "CameraPayload::RecordingGroupModes",
            CameraPayload::RecordingGroupModeDetail { .. } => {
                "CameraPayload::RecordingGroupModeDetail"
            }
            CameraPayload::ToggleRecordingGroupMode { .. } => {
                "CameraPayload::ToggleRecordingGroupMode"
            }
        }
    }

    fn admin_route_name(payload: &AdminPayload) -> &'static str {
        match payload {
            AdminPayload::ListUsersPage { .. } => "AdminPayload::ListUsersPage",
            AdminPayload::EditUserAlias { .. } => "AdminPayload::EditUserAlias",
            AdminPayload::ActionGroupsPage { .. } => "AdminPayload::ActionGroupsPage",
            AdminPayload::RoomCamerasPage { .. } => "AdminPayload::RoomCamerasPage",
            AdminPayload::ListActions => "AdminPayload::ListActions",
            AdminPayload::ListUsers => "AdminPayload::ListUsers",
            AdminPayload::Status => "AdminPayload::Status",
            AdminPayload::ConfirmBackup => "AdminPayload::ConfirmBackup",
            AdminPayload::CreateBackup => "AdminPayload::CreateBackup",
            AdminPayload::PromptAddUser => "AdminPayload::PromptAddUser",
            AdminPayload::PromptDeleteUser => "AdminPayload::PromptDeleteUser",
            AdminPayload::AddUser { .. } => "AdminPayload::AddUser",
            AdminPayload::CameraRooms => "AdminPayload::CameraRooms",
            AdminPayload::RoomCameras { .. } => "AdminPayload::RoomCameras",
            AdminPayload::RoomCameraDetail { .. } => "AdminPayload::RoomCameraDetail",
            AdminPayload::SetCameraManualArchive { .. } => "AdminPayload::SetCameraManualArchive",
            AdminPayload::RoomCameraSnapshot { .. } => "AdminPayload::RoomCameraSnapshot",
            AdminPayload::RoomCameraClip { .. } => "AdminPayload::RoomCameraClip",
            AdminPayload::PromptAddCamera { .. } => "AdminPayload::PromptAddCamera",
            AdminPayload::ConfirmDeleteCamera { .. } => "AdminPayload::ConfirmDeleteCamera",
            AdminPayload::DeleteCamera { .. } => "AdminPayload::DeleteCamera",
            AdminPayload::RecordingRules { .. } => "AdminPayload::RecordingRules",
            AdminPayload::PromptAddRecordingRule { .. } => "AdminPayload::PromptAddRecordingRule",
            AdminPayload::ToggleRecordingRule { .. } => "AdminPayload::ToggleRecordingRule",
            AdminPayload::ConfirmDeleteRecordingRule { .. } => {
                "AdminPayload::ConfirmDeleteRecordingRule"
            }
            AdminPayload::DeleteRecordingRule { .. } => "AdminPayload::DeleteRecordingRule",
            AdminPayload::CycleRecordingDefaultRetention { .. } => {
                "AdminPayload::CycleRecordingDefaultRetention"
            }
            AdminPayload::CycleRecordingStorageQuota { .. } => {
                "AdminPayload::CycleRecordingStorageQuota"
            }
            AdminPayload::UiBackground => "AdminPayload::UiBackground",
            AdminPayload::SetUiBackgroundCamera { .. } => "AdminPayload::SetUiBackgroundCamera",
            AdminPayload::CycleUiBackgroundInterval => "AdminPayload::CycleUiBackgroundInterval",
            AdminPayload::SetUiBackgroundRtspFallback { .. } => {
                "AdminPayload::SetUiBackgroundRtspFallback"
            }
            AdminPayload::UserProfile { .. } => "AdminPayload::UserProfile",
            AdminPayload::CycleUserRole { .. } => "AdminPayload::CycleUserRole",
            AdminPayload::CycleUserLanguage { .. } => "AdminPayload::CycleUserLanguage",
            AdminPayload::ResetUserAccess { .. } => "AdminPayload::ResetUserAccess",
            AdminPayload::UserRooms { .. } => "AdminPayload::UserRooms",
            AdminPayload::ToggleUserRoomAccess { .. } => "AdminPayload::ToggleUserRoomAccess",
            AdminPayload::UserRoomDevices { .. } => "AdminPayload::UserRoomDevices",
            AdminPayload::ToggleUserDeviceAccess { .. } => "AdminPayload::ToggleUserDeviceAccess",
            AdminPayload::InheritUserDeviceAccess { .. } => "AdminPayload::InheritUserDeviceAccess",
            AdminPayload::ToggleUserDeviceNotify { .. } => "AdminPayload::ToggleUserDeviceNotify",
            AdminPayload::ConfirmDeleteUser { .. } => "AdminPayload::ConfirmDeleteUser",
            AdminPayload::DeleteUser { .. } => "AdminPayload::DeleteUser",
            AdminPayload::RecordingRuleDetail { .. } => "AdminPayload::RecordingRuleDetail",
            AdminPayload::ToggleRecordingRuleDetail { .. } => {
                "AdminPayload::ToggleRecordingRuleDetail"
            }
            AdminPayload::PromptEditRecordingRule { .. } => "AdminPayload::PromptEditRecordingRule",
            AdminPayload::ToggleRecordingRuleNotify { .. } => {
                "AdminPayload::ToggleRecordingRuleNotify"
            }
            AdminPayload::DuplicateRecordingRule { .. } => "AdminPayload::DuplicateRecordingRule",
            AdminPayload::TestRecordingRule { .. } => "AdminPayload::TestRecordingRule",
            AdminPayload::ToggleRecordingRuleNoise { .. } => {
                "AdminPayload::ToggleRecordingRuleNoise"
            }
            AdminPayload::ToggleRecordingRulePreRoll { .. } => {
                "AdminPayload::ToggleRecordingRulePreRoll"
            }
            AdminPayload::CameraHealth { .. } => "AdminPayload::CameraHealth",
            AdminPayload::CheckCameraHealth { .. } => "AdminPayload::CheckCameraHealth",
            AdminPayload::ActivityLog { .. } => "AdminPayload::ActivityLog",
            AdminPayload::RecordingRuleGroups => "AdminPayload::RecordingRuleGroups",
            AdminPayload::RecordingRuleGroupsForRoom { .. } => {
                "AdminPayload::RecordingRuleGroupsForRoom"
            }
            AdminPayload::RecordingRuleGroupDetail { .. } => {
                "AdminPayload::RecordingRuleGroupDetail"
            }
            AdminPayload::RecordingRuleGroupDetailForRoom { .. } => {
                "AdminPayload::RecordingRuleGroupDetailForRoom"
            }
            AdminPayload::RecordingRuleGroupRules { .. } => "AdminPayload::RecordingRuleGroupRules",
            AdminPayload::RecordingRuleGroupRulesForRoom { .. } => {
                "AdminPayload::RecordingRuleGroupRulesForRoom"
            }
            AdminPayload::PromptCreateRecordingRuleGroup => {
                "AdminPayload::PromptCreateRecordingRuleGroup"
            }
            AdminPayload::PromptCreateRecordingRuleGroupForRoom { .. } => {
                "AdminPayload::PromptCreateRecordingRuleGroupForRoom"
            }
            AdminPayload::PromptCreateRecordingRuleGroupForWizard => {
                "AdminPayload::PromptCreateRecordingRuleGroupForWizard"
            }
            AdminPayload::PromptCreateRecordingRuleGroupForEdit { .. } => {
                "AdminPayload::PromptCreateRecordingRuleGroupForEdit"
            }
            AdminPayload::PromptRenameRecordingRuleGroup { .. } => {
                "AdminPayload::PromptRenameRecordingRuleGroup"
            }
            AdminPayload::PromptRenameRecordingRuleGroupForRoom { .. } => {
                "AdminPayload::PromptRenameRecordingRuleGroupForRoom"
            }
            AdminPayload::ToggleRecordingRuleGroup { .. } => {
                "AdminPayload::ToggleRecordingRuleGroup"
            }
            AdminPayload::ToggleRecordingRuleGroupForRoom { .. } => {
                "AdminPayload::ToggleRecordingRuleGroupForRoom"
            }
            AdminPayload::ToggleRecordingRuleGroupDetail { .. } => {
                "AdminPayload::ToggleRecordingRuleGroupDetail"
            }
            AdminPayload::ToggleRecordingRuleGroupDetailForRoom { .. } => {
                "AdminPayload::ToggleRecordingRuleGroupDetailForRoom"
            }
            AdminPayload::CycleRecordingRuleGroupAccess { .. } => {
                "AdminPayload::CycleRecordingRuleGroupAccess"
            }
            AdminPayload::CycleRecordingRuleGroupAccessForRoom { .. } => {
                "AdminPayload::CycleRecordingRuleGroupAccessForRoom"
            }
            AdminPayload::ConfirmDeleteRecordingRuleGroup { .. } => {
                "AdminPayload::ConfirmDeleteRecordingRuleGroup"
            }
            AdminPayload::ConfirmDeleteRecordingRuleGroupForRoom { .. } => {
                "AdminPayload::ConfirmDeleteRecordingRuleGroupForRoom"
            }
            AdminPayload::DeleteRecordingRuleGroup { .. } => {
                "AdminPayload::DeleteRecordingRuleGroup"
            }
            AdminPayload::DeleteRecordingRuleGroupForRoom { .. } => {
                "AdminPayload::DeleteRecordingRuleGroupForRoom"
            }
            AdminPayload::ToggleRecordingRuleGroupRule { .. } => {
                "AdminPayload::ToggleRecordingRuleGroupRule"
            }
            AdminPayload::ToggleRecordingRuleGroupRuleForRoom { .. } => {
                "AdminPayload::ToggleRecordingRuleGroupRuleForRoom"
            }
            AdminPayload::ToggleRuleGroupItem { .. } => "AdminPayload::ToggleRuleGroupItem",
            AdminPayload::EnsureDefaultRuleGroups => "AdminPayload::EnsureDefaultRuleGroups",
            AdminPayload::EnsureDefaultRuleGroupsForRoom { .. } => {
                "AdminPayload::EnsureDefaultRuleGroupsForRoom"
            }
            AdminPayload::EnsureDefaultRuleGroupsForWizard => {
                "AdminPayload::EnsureDefaultRuleGroupsForWizard"
            }
            AdminPayload::EnsureDefaultRuleGroupsForEdit { .. } => {
                "AdminPayload::EnsureDefaultRuleGroupsForEdit"
            }
            AdminPayload::ToggleUserVoice { .. } => "AdminPayload::ToggleUserVoice",
            AdminPayload::ToggleUserQuietHours { .. } => "AdminPayload::ToggleUserQuietHours",
            AdminPayload::CycleUserVoiceEngine { .. } => "AdminPayload::CycleUserVoiceEngine",
            AdminPayload::WizardActiveDays => "AdminPayload::WizardActiveDays",
            AdminPayload::WizardToggleActiveDay { .. } => "AdminPayload::WizardToggleActiveDay",
            AdminPayload::WizardTogglePreRoll => "AdminPayload::WizardTogglePreRoll",
            AdminPayload::WizardDraft { .. } => "AdminPayload::WizardDraft",
            AdminPayload::WizardResume { .. } => "AdminPayload::WizardResume",
            AdminPayload::WizardNew { .. } => "AdminPayload::WizardNew",
            AdminPayload::StartRecordingRuleWizard { .. } => {
                "AdminPayload::StartRecordingRuleWizard"
            }
            AdminPayload::WizardPickCamera { .. } => "AdminPayload::WizardPickCamera",
            AdminPayload::WizardSourcePage { .. } => "AdminPayload::WizardSourcePage",
            AdminPayload::WizardPickEntity { .. } => "AdminPayload::WizardPickEntity",
            AdminPayload::WizardPickMode { .. } => "AdminPayload::WizardPickMode",
            AdminPayload::WizardPickTail { .. } => "AdminPayload::WizardPickTail",
            AdminPayload::WizardPickRetention { .. } => "AdminPayload::WizardPickRetention",
            AdminPayload::WizardPickGroup { .. } => "AdminPayload::WizardPickGroup",
            AdminPayload::WizardCreateRule { .. } => "AdminPayload::WizardCreateRule",
            AdminPayload::WizardAdvancedText { .. } => "AdminPayload::WizardAdvancedText",
            AdminPayload::WizardConditions => "AdminPayload::WizardConditions",
            AdminPayload::WizardAddCondition => "AdminPayload::WizardAddCondition",
            AdminPayload::WizardConditionEntityPage { .. } => {
                "AdminPayload::WizardConditionEntityPage"
            }
            AdminPayload::WizardPickConditionEntity { .. } => {
                "AdminPayload::WizardPickConditionEntity"
            }
            AdminPayload::WizardPickConditionOperator { .. } => {
                "AdminPayload::WizardPickConditionOperator"
            }
            AdminPayload::WizardRemoveCondition { .. } => "AdminPayload::WizardRemoveCondition",
            AdminPayload::WizardToggleLogic => "AdminPayload::WizardToggleLogic",
            AdminPayload::WizardNextTail => "AdminPayload::WizardNextTail",
            AdminPayload::WizardPickWizardTail { .. } => "AdminPayload::WizardPickWizardTail",
            AdminPayload::WizardPickWizardRetention { .. } => {
                "AdminPayload::WizardPickWizardRetention"
            }
            AdminPayload::WizardActiveTime => "AdminPayload::WizardActiveTime",
            AdminPayload::WizardPickActiveTimePreset { .. } => {
                "AdminPayload::WizardPickActiveTimePreset"
            }
            AdminPayload::WizardPromptActiveTimeCustom => {
                "AdminPayload::WizardPromptActiveTimeCustom"
            }
            AdminPayload::WizardToggleGroup { .. } => "AdminPayload::WizardToggleGroup",
            AdminPayload::WizardConfirmGroups => "AdminPayload::WizardConfirmGroups",
            AdminPayload::WizardCreateCurrentRule => "AdminPayload::WizardCreateCurrentRule",
            AdminPayload::WizardAdvancedCurrentText => "AdminPayload::WizardAdvancedCurrentText",
            AdminPayload::RecordingRuleEditMenu { .. } => "AdminPayload::RecordingRuleEditMenu",
            AdminPayload::RecordingRuleEditActiveTime { .. } => {
                "AdminPayload::RecordingRuleEditActiveTime"
            }
            AdminPayload::SetRecordingRuleActiveTimePreset { .. } => {
                "AdminPayload::SetRecordingRuleActiveTimePreset"
            }
            AdminPayload::PromptRecordingRuleActiveTimeCustom { .. } => {
                "AdminPayload::PromptRecordingRuleActiveTimeCustom"
            }
            AdminPayload::RecordingRuleActiveDays { .. } => "AdminPayload::RecordingRuleActiveDays",
            AdminPayload::ToggleRecordingRuleActiveDay { .. } => {
                "AdminPayload::ToggleRecordingRuleActiveDay"
            }
            AdminPayload::RecordingRuleEditSensors { .. } => {
                "AdminPayload::RecordingRuleEditSensors"
            }
            AdminPayload::PromptEditRecordingRuleNumber { .. } => {
                "AdminPayload::PromptEditRecordingRuleNumber"
            }
            AdminPayload::CycleRecordingRuleLogic { .. } => "AdminPayload::CycleRecordingRuleLogic",
            AdminPayload::RecordingRuleEditSensorPage { .. } => {
                "AdminPayload::RecordingRuleEditSensorPage"
            }
            AdminPayload::RecordingRuleEditPickSensor { .. } => {
                "AdminPayload::RecordingRuleEditPickSensor"
            }
            AdminPayload::RecordingRuleEditPickSensorOperator { .. } => {
                "AdminPayload::RecordingRuleEditPickSensorOperator"
            }
            AdminPayload::DeleteRecordingRuleCondition { .. } => {
                "AdminPayload::DeleteRecordingRuleCondition"
            }
            AdminPayload::WizardGroups => "AdminPayload::WizardGroups",
            AdminPayload::WizardCancel => "AdminPayload::WizardCancel",
            AdminPayload::RecordingRuleEditGroups { .. } => "AdminPayload::RecordingRuleEditGroups",
            AdminPayload::ToggleRecordingRuleEditGroupItem { .. } => {
                "AdminPayload::ToggleRecordingRuleEditGroupItem"
            }
            AdminPayload::ActionGroups => "AdminPayload::ActionGroups",
            AdminPayload::ActionGroupDetail { .. } => "AdminPayload::ActionGroupDetail",
            AdminPayload::PromptCreateActionGroup => "AdminPayload::PromptCreateActionGroup",
            AdminPayload::PromptRenameActionGroup { .. } => "AdminPayload::PromptRenameActionGroup",
            AdminPayload::ConfirmDeleteActionGroup { .. } => {
                "AdminPayload::ConfirmDeleteActionGroup"
            }
            AdminPayload::DeleteActionGroup { .. } => "AdminPayload::DeleteActionGroup",
            AdminPayload::ActionGroupItems { .. } => "AdminPayload::ActionGroupItems",
            AdminPayload::ToggleActionGroupItem { .. } => "AdminPayload::ToggleActionGroupItem",
            AdminPayload::ToggleActionGroupAccess { .. } => "AdminPayload::ToggleActionGroupAccess",
            AdminPayload::ToggleActionGroupEnabled { .. } => {
                "AdminPayload::ToggleActionGroupEnabled"
            }
            AdminPayload::ExecuteActionGroup { .. } => "AdminPayload::ExecuteActionGroup",
            AdminPayload::HaNativeActionDetail { .. } => "AdminPayload::HaNativeActionDetail",
            AdminPayload::ToggleHaNativeActionAccess { .. } => {
                "AdminPayload::ToggleHaNativeActionAccess"
            }
            AdminPayload::ToggleHaNativeActionEnabled { .. } => {
                "AdminPayload::ToggleHaNativeActionEnabled"
            }
            AdminPayload::PromptHaNativeActionAlias { .. } => {
                "AdminPayload::PromptHaNativeActionAlias"
            }
            AdminPayload::ResetHaNativeActionAlias { .. } => {
                "AdminPayload::ResetHaNativeActionAlias"
            }
            AdminPayload::ExecuteHaNativeAction { .. } => "AdminPayload::ExecuteHaNativeAction",
            AdminPayload::ActionSchedules { .. } => "AdminPayload::ActionSchedules",
            AdminPayload::ActionScheduleDetail { .. } => "AdminPayload::ActionScheduleDetail",
            AdminPayload::PromptCreateActionScheduleTime { .. } => {
                "AdminPayload::PromptCreateActionScheduleTime"
            }
            AdminPayload::PromptEditActionScheduleTime { .. } => {
                "AdminPayload::PromptEditActionScheduleTime"
            }
            AdminPayload::ToggleActionScheduleDay { .. } => "AdminPayload::ToggleActionScheduleDay",
            AdminPayload::CycleActionScheduleCommand { .. } => {
                "AdminPayload::CycleActionScheduleCommand"
            }
            AdminPayload::ToggleActionScheduleEnabled { .. } => {
                "AdminPayload::ToggleActionScheduleEnabled"
            }
            AdminPayload::ConfirmDeleteActionSchedule { .. } => {
                "AdminPayload::ConfirmDeleteActionSchedule"
            }
            AdminPayload::DeleteActionSchedule { .. } => "AdminPayload::DeleteActionSchedule",
        }
    }

    #[tokio::test]
    #[ignore = "requires real Home Assistant configuration and database"]
    async fn test_sensor_render_preserves_payload_context() -> anyhow::Result<()> {
        let encoded_input = "AQMENAUYAA";
        let original_payload =
            Payload::from_string(encoded_input).expect("Failed to decode test payload");

        let paths = EnvPaths::load()
            .validate()
            .context("Error checking env variables.")?;

        let db_pool = db::init(
            &paths.db_url(),
            paths
                .migrations
                .to_str()
                .context("Путь к миграциям не валиден")?,
        )
        .await
        .context("Error initializing database pool.")?;

        let ha_client: Arc<dyn ha::HomeAssistantClient> =
            Arc::new(ha::init(paths.ha_url.clone(), paths.ha_token.clone()));

        let (recording_tx, _recording_rx) =
            tokio::sync::mpsc::channel::<crate::core::camera_recording::RecordingJob>(1);
        let app_config = Arc::new(AppConfig {
            html_ui: Default::default(),
            ha_client: ha_client.clone(),
            ha_current_states: None,
            ha_url: paths.ha_url.clone(),
            ha_token: paths.ha_token.clone(),
            db: db_pool,
            root_user: 0,

            // delete_chart_timeout_s: 600,
            // delete_help_messages_timeout_s: 30,
            delete_notification_messages_timeout_s: 5,
            // delete_error_messages_timeout_s: 5,
            ttl_notifications: 1,
            background_maintenance_interval_s: 15,
            event_refresh_min_interval_s: 5,
            session_ttl_hours: 24,
            telegram_retry_after_extra_delay_s: 1,
            default_language: crate::i18n::Language::Ru,
            camera_default_clip_s: 10,
            camera_clip_intervals_s: vec![5, 10, 15],
            camera_recording_max_tail_seconds: 300,
            camera_recording_max_segment_seconds: 300,
            camera_recording_max_parallel_jobs: 4,
            camera_recording_storage_root: "data/recordings".to_string(),
            camera_recording_tx: recording_tx,
            camera_recording_recovery: Default::default(),
            voice_enabled: false,
            voice_stt_provider: crate::options::VoiceSttProvider::HaPipeline,
            voice_command_engine: crate::options::VoiceCommandEngine::LocalParser,
            voice_ha_pipeline_id: None,
            voice_stt_sample_rate: 16_000,
            voice_confirm_dangerous: true,
            voice_pending_ttl_s: 60,
            voice_max_audio_size_mb: 10,
            voice_max_audio_duration_s: 30,
            voice_stt_timeout_s: 45,
            voice_show_recognized_text: true,
            voice_response_format: crate::options::VoiceResponseFormat::Text,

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
            camera_pre_roll_registry: Arc::new(
                crate::core::camera_pre_roll::CameraPreRollRegistry::new(),
            ),
            runtime_status: tokio::sync::RwLock::new(crate::models::RuntimeStatus::default()),
            notification_delivery: Default::default(),
        });

        let user_id = 219791289;

        let view = router(original_payload.clone(), user_id, app_config).await?;

        assert_eq!(
            view.payload,
            original_payload,
            "Context mismatch! The screen 'downgraded' the navigation state.\nExpected: {:?}\nActual: {:?}",
            original_payload,
            view.payload
        );

        Ok(())
    }
}
