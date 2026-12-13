use super::{CommandIntent, SerializableDeviceAction};
use crate::core::devices::{CriticalConsent, DeviceTargetSnapshot};
use crate::core::types::DisplaySource;
use crate::db::access::CommandReviewDevice;
use crate::{db, i18n::Language};
use anyhow::Result;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use std::collections::HashSet;

pub(super) struct CommandReview<'a> {
    scope_label: Option<&'a str>,
    action: SerializableDeviceAction,
    devices: Vec<CommandReviewDevice>,
    unavailable: usize,
}

impl<'a> CommandReview<'a> {
    pub(super) async fn load(
        intent: &'a CommandIntent,
        user: u64,
        admin: bool,
        admission: &str,
        pool: &SqlitePool,
    ) -> Result<Option<Self>> {
        let (mut ids, action, scope) = match intent {
            CommandIntent::DeviceAction { device_id, action } => (vec![*device_id], *action, None),
            CommandIntent::MultiDeviceAction { device_ids, action } => {
                (device_ids.clone(), *action, None)
            }
            CommandIntent::ScopedLightsAction {
                targets,
                action,
                scope_label,
                room_id,
            } if admin => (
                targets.iter().map(|target| target.device_id).collect(),
                *action,
                Some((targets.as_slice(), scope_label.as_str(), *room_id)),
            ),
            _ => return Ok(None),
        };
        let mut distinct = HashSet::new();
        ids.retain(|id| distinct.insert(*id));
        let mut devices =
            db::access::command_review_devices(user, admin, admission, &ids, pool).await?;
        if let Some((targets, _, room_id)) = scope {
            devices.retain(|device| {
                room_id.is_none_or(|room| room == device.room_id)
                    && targets.iter().any(|target| {
                        target.device_id == device.id
                            && target.entity_id == device.entity_id
                            && target.room_id == device.room_id
                    })
            });
        }
        Ok(Some(Self {
            scope_label: scope.map(|(_, label, _)| label),
            action,
            unavailable: ids.len() - devices.len(),
            devices,
        }))
    }

    pub(super) fn digest(&self, id: i64, admission: &str) -> Result<Option<[u8; 16]>> {
        if self.devices.is_empty() {
            return Ok(None);
        }
        let encoded = serde_json::to_vec(&(1u8, id, admission, self.action, &self.devices))?;
        let mut scope = [0; 16];
        scope.copy_from_slice(&Sha256::digest(encoded)[..16]);
        Ok(Some(scope))
    }

    pub(super) fn dispatch_targets(&self) -> Vec<DeviceTargetSnapshot> {
        self.devices
            .iter()
            .map(|device| DeviceTargetSnapshot {
                device_id: device.id,
                entity_id: device.entity_id.clone(),
                room_id: device.room_id,
            })
            .collect()
    }

    pub(super) fn critical_consents(&self) -> Vec<CriticalConsent> {
        self.devices
            .iter()
            .filter(|device| device.critical)
            .map(|device| {
                CriticalConsent::new(
                    device.id,
                    device.entity_id.clone(),
                    self.action.to_device_action(),
                )
            })
            .collect()
    }

    pub(super) fn describe(&self, lang: Language, mut track: impl FnMut(DisplaySource)) -> String {
        let en = lang == Language::En;
        let verb = match (self.action, en) {
            (SerializableDeviceAction::TurnOn, true) => "Turn on",
            (SerializableDeviceAction::TurnOn, false) => "Включить",
            (SerializableDeviceAction::TurnOff, true) => "Turn off",
            (SerializableDeviceAction::TurnOff, false) => "Выключить",
            (SerializableDeviceAction::Toggle, true) => "Toggle",
            (SerializableDeviceAction::Toggle, false) => "Переключить",
        };
        let count = self.devices.len();
        let mut text = match (count, en) {
            (0, true) => "No targets available for this command.".into(),
            (0, false) => "Для этой команды сейчас нет доступных целей.".into(),
            (_, true) => format!("{verb} · {count} devices. Confirm sending?"),
            (_, false) => format!("{verb} · {count} устройств. Подтвердить отправку?"),
        };
        if let Some(label) = self.scope_label {
            text = format!("{label}\n{text}");
        }
        for device in &self.devices {
            let marker = if device.critical { "⚠" } else { "•" };
            let entity_id = &device.entity_id;
            if let Some(name) = device
                .alias
                .as_deref()
                .filter(|name| !name.trim().is_empty() && *name != entity_id)
            {
                text.push_str(&format!("\n{marker} {name} ({entity_id})"));
            } else {
                text.push_str(&format!("\n{marker} {entity_id}"));
            }
            track(DisplaySource::Device {
                id: device.id,
                entity_id: entity_id.clone(),
            });
        }
        if self.unavailable > 0 {
            text.push_str(&if en {
                format!("\nCurrently unavailable targets: {}.", self.unavailable)
            } else {
                format!("\nСейчас недоступно целей: {}.", self.unavailable)
            });
        }
        text
    }
}
