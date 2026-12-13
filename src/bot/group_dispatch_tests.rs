use super::*;
use crate::core::action_groups::{execute_action_group, ActionActor};
use crate::db::action_groups::{ActionGroupCommand, ActionScheduleCommand, ActionTargetRef};

#[derive(Clone, Copy, Debug)]
enum PolicyChange {
    Disable,
    Delete,
    Restrict,
}

async fn group_fixture() -> anyhow::Result<(Arc<AppConfig>, Arc<FakeHa>, i64)> {
    let (config, ha) = setup().await?;
    second_light(&config, &ha).await?;
    let group = confirmation_test_group(&config).await?;
    db::action_groups::toggle_action_group_item(group, 4, &config.db).await?;
    db::add_user(config.root_user, &config.db).await?;
    Ok((config, ha, group))
}

async fn change_policy(config: &AppConfig, group: i64, change: PolicyChange) -> anyhow::Result<()> {
    match change {
        PolicyChange::Disable => {
            sqlx::query("UPDATE action_groups SET enabled = 0 WHERE id = ?")
                .bind(group)
                .execute(&config.db)
                .await?;
        }
        PolicyChange::Delete => db::action_groups::delete_action_group(group, &config.db).await?,
        PolicyChange::Restrict => {
            sqlx::query("UPDATE action_groups SET access_scope = 'admin_only' WHERE id = ?")
                .bind(group)
                .execute(&config.db)
                .await?;
        }
    }
    Ok(())
}

async fn barrier(notification: &tokio::sync::Notify) -> anyhow::Result<()> {
    tokio::time::timeout(std::time::Duration::from_secs(2), notification.notified()).await?;
    Ok(())
}

async fn add_group_test_light(
    config: &AppConfig,
    ha: &FakeHa,
    entity_id: &str,
) -> anyhow::Result<i64> {
    db::devices::sync_device(entity_id, "bedroom", entity_id, "light", &config.db).await?;
    db::subscriptions::toggle_hidden(entity_id, &config.db).await?;
    ha.states.lock().unwrap().push(entity(entity_id, "off"));
    Ok(
        sqlx::query_scalar("SELECT id FROM devices WHERE entity_id=?")
            .bind(entity_id)
            .fetch_one(&config.db)
            .await?,
    )
}

fn group_callback_replies(user: u64) -> Vec<(u16, serde_json::Value)> {
    use serde_json::json;
    vec![
        (200, json!({"ok":true,"result":true})),
        (
            200,
            json!({"ok":true,"result":{"message_id":7,"date":1,
            "chat":{"id":user,"type":"private"},"text":"OK"}}),
        ),
    ]
}

async fn dispatch_group_callback(
    config: &Arc<AppConfig>,
    bot: &teloxide::Bot,
    storage: &Arc<teloxide::dispatching::dialogue::InMemStorage<crate::bot::State>>,
    user: u64,
    update: u32,
    action: Payload,
) -> anyhow::Result<()> {
    let update = serde_json::json!({"update_id":update,"callback_query":{
        "id":format!("group-{update}"),"from":{"id":user,"is_bot":false,"first_name":"Owner"},
        "chat_instance":"private","data":action.to_string(),
        "message":{"message_id":7,"date":1,"chat":{"id":user,"type":"private"},"text":"Group"}
    }});
    assert!(crate::bot::published_form_tests::dispatch(config, bot, storage, update).await?);
    Ok(())
}

#[tokio::test]
async fn classic_group_dispatch_skips_a_removed_member_and_keeps_the_approved_set(
) -> anyhow::Result<()> {
    use crate::db::action_groups::{self, ActionGroupItemsFilter};
    use crate::models::UiMessageMode;
    use teloxide::dispatching::dialogue::InMemStorage;

    db::user::with_test_admission_capacity(8, async {
        let (config, ha, group) = group_fixture().await?;
        let third = add_group_test_light(&config, &ha, "light.third").await?;
        let outsider = add_group_test_light(&config, &ha, "light.outside").await?;
        action_groups::toggle_action_group_item(group, third, &config.db).await?;
        let approved = action_groups::list_action_group_items(group, &config.db).await?;
        assert_eq!(approved.len(), 3);
        let user = 42;
        let admin = config.root_user;
        let view = open(&config, ControlPayload::ActionGroupDetail { group }).await?;
        let action = generated_group_buttons(&view).remove(0);
        let Payload::Control(ControlPayload::ConfirmAction { id }) = action else {
            panic!("expected a persisted group action");
        };
        let action = Payload::Control(ControlPayload::ConfirmAction { id });
        let admin_route = Payload::Admin(AdminPayload::ActionGroupItems {
            group,
            page: 0,
            filter: ActionGroupItemsFilter::All,
        });
        for (chat, route) in [(user, view.payload), (admin, admin_route)] {
            crate::core::update_user_state_with_mode(
                &config,
                chat,
                7,
                &route.to_string(),
                UiMessageMode::Photo,
            )
            .await;
        }

        ha.pause_next_write.store(true, Ordering::SeqCst);
        let storage = InMemStorage::new();
        let (bot, receipt) = mock_telegram_edits(group_callback_replies(user)).await?;
        dispatch_group_callback(&config, &bot, &storage, user, 101, action.clone()).await?;
        barrier(&ha.write_started).await?;
        assert_eq!(ha.calls.lock().unwrap()[0].1, approved[0].entity_id);

        for (update, device) in [(102, approved[1].device_id), (103, outsider)] {
            let (bot, edit) = mock_telegram_edits(group_callback_replies(admin)).await?;
            dispatch_group_callback(
                &config,
                &bot,
                &storage,
                admin,
                update,
                Payload::Admin(AdminPayload::ToggleActionGroupItem {
                    group,
                    device,
                    page: 0,
                    filter: ActionGroupItemsFilter::All,
                }),
            )
            .await?;
            tokio::time::timeout(std::time::Duration::from_secs(5), edit).await???;
        }
        let now_selected = action_groups::list_action_group_items(group, &config.db).await?;
        assert!(!now_selected
            .iter()
            .any(|target| target.device_id == approved[1].device_id));
        assert!(now_selected
            .iter()
            .any(|target| target.device_id == outsider));

        ha.release_write.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(5), receipt).await???;
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            db::user::wait_admission_tasks(),
        )
        .await?;
        let record = db::ui_confirmations::get(id, user, &config.db)
            .await?
            .unwrap();
        let result: ActionResult = serde_json::from_str(&record.result_json.unwrap())?;
        assert_eq!(result.outcome, Outcome::Partial);
        assert_eq!(
            result
                .targets
                .iter()
                .map(|target| (target.id, target.outcome))
                .collect::<Vec<_>>(),
            vec![
                (approved[0].device_id, Outcome::Sent),
                (approved[1].device_id, Outcome::Failed),
                (approved[2].device_id, Outcome::Sent),
            ]
        );
        let (bot, replay) = mock_telegram_edits(group_callback_replies(user)).await?;
        dispatch_group_callback(&config, &bot, &storage, user, 104, action).await?;
        tokio::time::timeout(std::time::Duration::from_secs(5), replay).await???;
        assert_eq!(
            ha.calls
                .lock()
                .unwrap()
                .iter()
                .map(|call| call.1.clone())
                .collect::<Vec<_>>(),
            [approved[0].entity_id.clone(), approved[2].entity_id.clone()]
        );
        anyhow::Ok(())
    })
    .await
}

#[tokio::test]
async fn classic_group_receipt_preserves_previous_sends_when_local_validation_fails(
) -> anyhow::Result<()> {
    use crate::db::action_groups;
    use crate::models::UiMessageMode;
    use std::time::Duration;
    use teloxide::dispatching::dialogue::InMemStorage;

    db::user::with_test_admission_capacity(8, async {
        let (config, ha, group) = group_fixture().await?;
        let third = add_group_test_light(&config, &ha, "light.third").await?;
        action_groups::toggle_action_group_item(group, third, &config.db).await?;
        let approved = action_groups::list_action_group_items(group, &config.db).await?;
        let user = 42;
        let view = open(&config, ControlPayload::ActionGroupDetail { group }).await?;
        let button = generated_group_buttons(&view).remove(0);
        let Payload::Control(ControlPayload::ConfirmAction { id }) = button else {
            panic!("expected a persisted group action");
        };
        crate::core::update_user_state_with_mode(
            &config, user, 7, &view.payload.to_string(), UiMessageMode::Photo,
        ).await;
        ha.pause_next_write.store(true, Ordering::SeqCst);
        let storage = InMemStorage::new();
        let (bot, receipt) = mock_telegram_edits(group_callback_replies(user)).await?;
        dispatch_group_callback(&config, &bot, &storage, user, 201, button.clone()).await?;
        barrier(&ha.write_started).await?;
        assert_eq!(ha.calls.lock().unwrap()[0].1, approved[0].entity_id);

        // SQLx cannot decode this one override as the declared integer,
        // including when loading the result's display labels.
        sqlx::query("INSERT INTO user_device_access(user_id,entity_id,can_view,can_control) VALUES(42,?,1,'fault')")
            .bind(&approved[1].entity_id).execute(&config.db).await?;
        assert!(db::access::can_control_device(user, false, approved[1].device_id, &config.db).await.is_err());
        ha.release_write.notify_one();
        tokio::time::timeout(Duration::from_secs(5), db::user::wait_admission_tasks()).await?;

        let stored = db::ui_confirmations::get(id, user, &config.db).await?.unwrap();
        let stored_json = stored.result_json.expect("the receipt must outlive the metadata error");
        let result: ActionResult = serde_json::from_str(&stored_json)?;
        assert_eq!(result.outcome, Outcome::Partial);
        assert_eq!(result.targets.iter().map(|target| (target.id, target.outcome)).collect::<Vec<_>>(), vec![
            (approved[0].device_id, Outcome::Sent),
            (approved[1].device_id, Outcome::Failed),
            (approved[2].device_id, Outcome::Sent),
        ]);
        assert_eq!(stored.result_text.as_deref(), Some(result.summary(config.default_language).as_str()));
        let requests = tokio::time::timeout(Duration::from_secs(5), receipt).await???;
        let summary = requests[1].to_string();
        assert!(summary.contains("Команды отправлены 2 из 3"), "{summary}");
        assert!(!summary.contains(&approved[1].display_name));

        sqlx::query("DELETE FROM user_device_access WHERE user_id=42 AND entity_id=?")
            .bind(&approved[1].entity_id).execute(&config.db).await?;
        let (bot, replay) = mock_telegram_edits(group_callback_replies(user)).await?;
        dispatch_group_callback(&config, &bot, &storage, user, 202, button).await?;
        let requests = tokio::time::timeout(Duration::from_secs(5), replay).await???;
        assert!(requests[1].to_string().contains("Команды отправлены 2 из 3"));
        tokio::time::timeout(Duration::from_secs(5), db::user::wait_admission_tasks()).await?;
        let stored = db::ui_confirmations::get(id, user, &config.db).await?.unwrap();
        assert_eq!(stored.result_json.as_deref(), Some(stored_json.as_str()));
        assert_eq!(ha.calls.lock().unwrap().iter().map(|call| call.1.clone()).collect::<Vec<_>>(),
            [approved[0].entity_id.clone(), approved[2].entity_id.clone()]);
        anyhow::Ok(())
    }).await
}

#[tokio::test]
async fn group_review_stays_bound_to_the_device_it_showed() -> anyhow::Result<()> {
    let (config, ha, group) = group_fixture().await?;
    let group_route = ControlPayload::ActionGroupDetail { group };
    let original = generated_group_buttons(&open(&config, group_route.clone()).await?);
    let Payload::Control(ControlPayload::ConfirmAction { id }) = original[0] else {
        panic!("expected a persisted group action");
    };
    let stored = db::ui_confirmations::get(id, 42, &config.db)
        .await?
        .unwrap();
    sqlx::query("UPDATE devices SET entity_id='light.replacement' WHERE id=4")
        .execute(&config.db)
        .await?;
    ha.states
        .lock()
        .unwrap()
        .iter_mut()
        .find(|state| state.entity_id == "light.second")
        .unwrap()
        .entity_id = "light.replacement".into();

    let current = generated_group_buttons(&open(&config, group_route).await?);
    assert!(original.iter().all(|button| !current.contains(button)));
    let untouched = db::ui_confirmations::get(id, 42, &config.db)
        .await?
        .unwrap();
    assert_eq!(untouched.action_json, stored.action_json);
    router(original[0].clone(), 42, config.clone()).await?;
    let outcome = db::ui_confirmations::get(id, 42, &config.db)
        .await?
        .unwrap();
    let result: ActionResult = serde_json::from_str(outcome.result_json.as_deref().unwrap())?;
    assert_eq!(result.outcome, Outcome::Failed);
    assert!(ha.calls.lock().unwrap().is_empty());

    let Payload::Control(ControlPayload::ConfirmAction { id }) = current[0] else {
        panic!("expected a new bound group action");
    };
    let fresh = db::ui_confirmations::get(id, 42, &config.db)
        .await?
        .unwrap();
    let mut legacy: serde_json::Value = serde_json::from_str(&fresh.action_json)?;
    legacy.as_object_mut().unwrap().remove("displayed_devices");
    let legacy_id = db::ui_confirmations::create(42, &legacy.to_string(), &config.db).await?;
    router(
        Payload::Control(ControlPayload::ConfirmAction { id: legacy_id }),
        42,
        config.clone(),
    )
    .await?;
    let receipt = db::ui_confirmations::get(legacy_id, 42, &config.db)
        .await?
        .unwrap();
    let result: ActionResult = serde_json::from_str(receipt.result_json.as_deref().unwrap())?;
    assert_eq!(result.outcome, Outcome::Sent);
    assert_eq!(ha.calls.lock().unwrap().len(), 2);
    Ok(())
}

#[tokio::test]
async fn group_button_stops_after_policy_revocation_and_preserves_partial_receipt(
) -> anyhow::Result<()> {
    for change in [
        PolicyChange::Disable,
        PolicyChange::Delete,
        PolicyChange::Restrict,
    ] {
        let (config, ha, group) = group_fixture().await?;
        let view = open(&config, ControlPayload::ActionGroupDetail { group }).await?;
        let button = generated_group_buttons(&view).remove(0);
        let Payload::Control(ControlPayload::ConfirmAction { id }) = button.clone() else {
            panic!();
        };
        ha.pause_next_write.store(true, Ordering::SeqCst);
        let request = tokio::spawn(router(button.clone(), 42, config.clone()));
        barrier(&ha.write_started).await?;
        change_policy(&config, group, change).await?;
        ha.release_write.notify_one();
        request.await??;
        let record = db::ui_confirmations::get(id, 42, &config.db)
            .await?
            .unwrap();
        let result: ActionResult = serde_json::from_str(&record.result_json.unwrap())?;
        assert_eq!(result.outcome, Outcome::Partial, "{change:?}");
        assert_eq!(result.targets.len(), 2);
        assert_eq!(result.targets[0].outcome, Outcome::Sent);
        assert_eq!(result.targets[1].outcome, Outcome::Failed);
        assert!(result.targets[1]
            .reason
            .as_deref()
            .unwrap()
            .contains("Группа"));
        router(button, 42, config.clone()).await?;
        assert_eq!(ha.calls.lock().unwrap().len(), 1, "{change:?}");
    }
    Ok(())
}

#[tokio::test]
async fn group_toggle_read_rechecks_policy_for_user_root_and_schedule() -> anyhow::Result<()> {
    for actor in [
        ActionActor::User(42),
        ActionActor::User(1),
        ActionActor::Schedule { schedule_id: 1 },
    ] {
        for change in [
            PolicyChange::Disable,
            PolicyChange::Delete,
            PolicyChange::Restrict,
        ] {
            let (config, ha, group) = group_fixture().await?;
            ha.pause_next_read.store(true, Ordering::SeqCst);
            let request = tokio::spawn(execute_action_group(
                group,
                ActionGroupCommand::Toggle,
                actor,
                config.clone(),
            ));
            barrier(&ha.read_started).await?;
            change_policy(&config, group, change).await?;
            ha.release_read.notify_one();
            let result = request.await??;
            let permitted =
                matches!(change, PolicyChange::Restrict) && !matches!(actor, ActionActor::User(42));
            assert_eq!(
                result.result.outcome,
                if permitted {
                    Outcome::Sent
                } else {
                    Outcome::Failed
                },
                "{actor:?} {change:?}"
            );
            assert_eq!(
                ha.calls.lock().unwrap().len(),
                if permitted { 2 } else { 0 },
                "{actor:?} {change:?}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn group_between_calls_rechecks_pause_delete_and_preserves_admin_scope_policy(
) -> anyhow::Result<()> {
    for actor in [
        ActionActor::User(1),
        ActionActor::Schedule { schedule_id: 1 },
    ] {
        for change in [
            PolicyChange::Disable,
            PolicyChange::Delete,
            PolicyChange::Restrict,
        ] {
            let (config, ha, group) = group_fixture().await?;
            ha.pause_next_write.store(true, Ordering::SeqCst);
            let request = tokio::spawn(execute_action_group(
                group,
                ActionGroupCommand::TurnOff,
                actor,
                config.clone(),
            ));
            barrier(&ha.write_started).await?;
            change_policy(&config, group, change).await?;
            ha.release_write.notify_one();
            let result = request.await??;
            let permitted = matches!(change, PolicyChange::Restrict);
            assert_eq!(
                result.result.outcome,
                if permitted {
                    Outcome::Sent
                } else {
                    Outcome::Partial
                },
                "{actor:?} {change:?}"
            );
            assert_eq!(
                ha.calls.lock().unwrap().len(),
                if permitted { 2 } else { 1 }
            );
            assert_eq!(result.result.targets[0].outcome, Outcome::Sent);
        }
    }
    Ok(())
}

#[tokio::test]
async fn allowed_group_button_sends_each_member_once_and_never_replays() -> anyhow::Result<()> {
    let (config, ha, group) = group_fixture().await?;
    let view = open(&config, ControlPayload::ActionGroupDetail { group }).await?;
    let button = generated_group_buttons(&view).remove(0);
    router(button.clone(), 42, config.clone()).await?;
    router(button, 42, config.clone()).await?;
    let calls = ha.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_ne!(calls[0].1, calls[1].1);
    Ok(())
}

#[tokio::test]
async fn persisted_schedule_group_stops_on_pause_delete_and_retains_its_scope_policy(
) -> anyhow::Result<()> {
    use crate::core::action_schedules::{execute_reserved_at, plan_at};
    use crate::db::action_groups::runs;
    use chrono::TimeZone;
    for change in [
        PolicyChange::Disable,
        PolicyChange::Delete,
        PolicyChange::Restrict,
    ] {
        let (config, ha, group) = group_fixture().await?;
        db::action_groups::create_action_schedule(
            ActionTargetRef::BotGroup(group),
            ActionScheduleCommand::TurnOff,
            720,
            127,
            &config.db,
        )
        .await?;
        let now = Utc.with_ymd_and_hms(2026, 9, 30, 12, 0, 0).unwrap();
        plan_at(&config, now).await?;
        let run = runs::pending(&config.db).await?.remove(0);
        ha.pause_next_write.store(true, Ordering::SeqCst);
        let request = {
            let config = config.clone();
            let run = run.clone();
            tokio::spawn(async move { execute_reserved_at(&config, &run, now.timestamp()).await })
        };
        barrier(&ha.write_started).await?;
        change_policy(&config, group, change).await?;
        ha.release_write.notify_one();
        request.await??;
        execute_reserved_at(&config, &run, now.timestamp()).await?;
        let saved: runs::ScheduleRun =
            sqlx::query_as("SELECT * FROM action_schedule_runs WHERE id = ?")
                .bind(run.id)
                .fetch_one(&config.db)
                .await?;
        let permitted = matches!(change, PolicyChange::Restrict);
        assert_eq!(
            saved.status,
            if permitted { "sent" } else { "partial" },
            "{change:?}"
        );
        let results: Vec<crate::core::action_results::TargetResult> =
            serde_json::from_str(&saved.result_json)?;
        assert_eq!(results[0].outcome, Outcome::Sent);
        assert_eq!(
            results[1].outcome,
            if permitted {
                Outcome::Sent
            } else {
                Outcome::Failed
            }
        );
        assert_eq!(
            ha.calls.lock().unwrap().len(),
            if permitted { 2 } else { 1 }
        );
    }
    Ok(())
}
