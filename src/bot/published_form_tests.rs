use super::*;
use crate::bot::router::{AdminPayload, Payload};
use crate::models::UiMessageMode;
use anyhow::Result;
use serde_json::{json, Value};
use teloxide::types::{Me, UpdateId};

fn text(update: u32, text: &str) -> Value {
    json!({"update_id":update,"message":{"message_id":update,"date":1,
        "from":{"id":1,"is_bot":false,"first_name":"Owner"},
        "chat":{"id":1,"type":"private"},"text":text}})
}

pub(super) async fn dispatch(
    config: &Arc<AppConfig>,
    bot: &Bot,
    storage: &Arc<InMemStorage<State>>,
    update: Value,
) -> Result<bool> {
    let id = UpdateId(update["update_id"].as_u64().unwrap() as u32);
    let kind = if let Some(callback) = update.get("callback_query") {
        UpdateKind::CallbackQuery(serde_json::from_value(callback.clone())?)
    } else {
        UpdateKind::Message(serde_json::from_value(update["message"].clone())?)
    };
    let update = Update { id, kind };
    let me: Me = serde_json::from_value(json!({"id":99,"is_bot":true,
        "first_name":"Test","username":"test_bot","can_join_groups":false,
        "can_read_all_group_messages":false,"supports_inline_queries":false,"has_main_web_app":false}))?;
    let result = schema()
        .dispatch(dptree::deps![
            update,
            bot.clone(),
            config.clone(),
            storage.clone(),
            me
        ])
        .await;
    match result {
        std::ops::ControlFlow::Break(result) => {
            result?;
            Ok(true)
        }
        std::ops::ControlFlow::Continue(_) => Ok(false),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FormCase {
    Visible,
    Help,
    Cancel,
    Expired,
    Rejected,
    Pending,
    Superseded,
}

#[tokio::test]
async fn schema_accepts_text_only_for_a_delivered_current_form() -> Result<()> {
    for case in [
        FormCase::Visible,
        FormCase::Help,
        FormCase::Cancel,
        FormCase::Expired,
        FormCase::Rejected,
        FormCase::Pending,
        FormCase::Superseded,
    ] {
        let config = crate::test_support::config().await;
        let storage = InMemStorage::<State>::new();
        let user = config.root_user;
        db::add_user(user, &config.db).await?;
        crate::core::update_user_state_with_mode(
            &config,
            user,
            7,
            &Payload::Admin(AdminPayload::ListUsers).to_string(),
            UiMessageMode::Photo,
        )
        .await;
        let update = json!({"update_id":1,"callback_query":{
            "id":"open-form","from":{"id":1,"is_bot":false,"first_name":"Owner"},
            "chat_instance":"private","data":Payload::Admin(AdminPayload::PromptAddUser).to_string(),
            "message":{"message_id":7,"date":1,"chat":{"id":1,"type":"private"},"text":"Admin"}
        }});
        let good = (
            200,
            json!({"ok":true,"result":{"message_id":7,"date":1,
            "chat":{"id":1,"type":"private"},"text":"OK"}}),
        );
        let ack = (200, json!({"ok":true,"result":true}));
        let bad = (
            400,
            json!({"ok":false,"error_code":400,"description":"Bad Request: can't parse entities"}),
        );
        let responses = match case {
            FormCase::Visible | FormCase::Pending => vec![ack.clone(), good.clone(), ack, good],
            FormCase::Help | FormCase::Cancel => {
                vec![ack.clone(), good.clone(), good.clone(), ack, good]
            }
            FormCase::Superseded => vec![ack.clone(), good.clone(), ack, good],
            FormCase::Expired => vec![ack, good],
            FormCase::Rejected => vec![ack, bad.clone(), bad, good.clone(), good],
        };
        let (bot, server) = router::control_tests::mock_telegram_edits(responses).await?;
        let ui_lock = config.ui_lock_for(user);
        let pending = if matches!(case, FormCase::Superseded | FormCase::Pending) {
            Some(ui_lock.lock().await)
        } else {
            None
        };
        assert!(
            dispatch(&config, &bot, &storage, update).await?,
            "opening update dropped: {case:?}"
        );
        if case == FormCase::Superseded {
            let first = config.view_updates.get(&user).unwrap().clone();
            let help = tokio::spawn({
                let config = config.clone();
                let bot = bot.clone();
                let storage = storage.clone();
                async move { dispatch(&config, &bot, &storage, text(2, "/help")).await }
            });
            tokio::time::timeout(Duration::from_secs(2), first.cancelled()).await?;
            drop(pending);
            assert!(help.await??, "/help update dropped: {case:?}");
        } else {
            if case == FormCase::Pending {
                assert!(!dispatch(&config, &bot, &storage, text(2, "34567")).await?);
                assert!(!db::user_exists(34567, &config.db).await);
                drop(pending);
            }
            tokio::time::timeout(Duration::from_secs(3), async {
                while config.view_updates.contains_key(&user) {
                    tokio::task::yield_now().await;
                }
            })
            .await?;
            assert_eq!(
                config.published_form_is_current(user),
                case != FormCase::Rejected,
                "{case:?}"
            );
            if matches!(case, FormCase::Help | FormCase::Cancel) {
                let command = if case == FormCase::Help {
                    "/help"
                } else {
                    "/cancel"
                };
                assert!(dispatch(&config, &bot, &storage, text(2, command)).await?);
                assert!(!config.published_form_is_current(user));
            }
            if case == FormCase::Expired {
                config.sessions.get_mut(&user).unwrap().last_seen_at =
                    chrono::Utc::now() - chrono::Duration::hours(25);
            }
        }
        let accepted = dispatch(&config, &bot, &storage, text(3, "23456")).await?;
        assert_eq!(
            accepted,
            case != FormCase::Expired,
            "routed input: {case:?}"
        );
        assert_eq!(
            db::user_exists(23456, &config.db).await,
            matches!(case, FormCase::Visible | FormCase::Pending),
            "{case:?}"
        );
        server.abort();
    }
    Ok(())
}

fn callback(update: u32, payload: Payload) -> Value {
    json!({"update_id":update,"callback_query":{
        "id":format!("callback-{update}"),"from":{"id":1,"is_bot":false,"first_name":"Owner"},
        "chat_instance":"private","data":payload.to_string(),
        "message":{"message_id":7,"date":1,"chat":{"id":1,"type":"private"},"text":"Admin"}
    }})
}

async fn wait_for_publication(config: &AppConfig) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while config.view_updates.contains_key(&config.root_user) {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn applied_help_cannot_leave_temperature_input_armed_when_context_save_fails() -> Result<()> {
    let (config, storage, form) = temperature_menu().await?;
    open_temperature_form(&config, &storage, 8501, form.clone()).await?;
    let old_temperature = bedroom_temperature(&config).await?;
    assert_eq!(old_temperature, Some(22.0));

    sqlx::query(
        "CREATE TRIGGER fail_help_save BEFORE UPDATE OF current_context ON users
         BEGIN SELECT RAISE(ABORT, 'fixture: context save failed'); END",
    )
    .execute(&config.db)
    .await?;
    let (bot, help) = router::control_tests::mock_telegram_edits(vec![
        temperature_card_reply(),
        (200, json!({"ok":true,"result":true})),
    ])
    .await?;
    assert!(dispatch(&config, &bot, &storage, text(8502, "/help")).await?);
    let requests = tokio::time::timeout(Duration::from_secs(5), help).await???;
    assert!(requests[0]["method"]
        .as_str()
        .unwrap()
        .to_ascii_lowercase()
        .contains("editmessage"));
    assert_eq!(
        config
            .sessions
            .get(&config.root_user)
            .unwrap()
            .current_context,
        form.to_string(),
        "the context must still be stale for this regression",
    );
    sqlx::query("DROP TRIGGER fail_help_save")
        .execute(&config.db)
        .await?;

    let (bot, stale) =
        router::control_tests::mock_telegram_edits(vec![temperature_card_reply()]).await?;
    dispatch(&config, &bot, &storage, text(8503, "23")).await?;
    wait_for_publication(&config).await?;
    assert_eq!(
        bedroom_temperature(&config).await?,
        old_temperature,
        "an input from the hidden form must not reach HA",
    );
    assert!(!config.published_form_is_current(config.root_user));
    stale.abort();
    config.climate_controls.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn rejected_replacement_keeps_the_form_and_uncertain_replacement_suspends_it() -> Result<()> {
    for unknown in [false, true] {
        let (config, storage, form) = temperature_menu().await?;
        open_temperature_form(&config, &storage, 8511, form.clone()).await?;
        assert_eq!(bedroom_temperature(&config).await?, Some(22.0));
        let bad = (
            400,
            json!({"ok":false,"error_code":400,"description":"Bad Request: can't parse entities"}),
        );
        let edit = if unknown {
            // A response was received, but it does not identify the edited message.
            (200, json!({"ok":true,"result":true}))
        } else {
            bad.clone()
        };
        let (bot, help) = router::control_tests::mock_telegram_edits(vec![edit, bad]).await?;
        assert!(dispatch(&config, &bot, &storage, text(8512, "/help"))
            .await
            .is_err());
        let requests = tokio::time::timeout(Duration::from_secs(5), help).await???;
        assert!(requests[0]["method"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("editmessage"));
        assert!(requests[1]["method"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("sendphoto"));
        assert_eq!(config.published_form_is_current(config.root_user), !unknown);

        if unknown {
            let (bot, server) = router::control_tests::mock_telegram_edits(vec![]).await?;
            assert!(!dispatch(&config, &bot, &storage, text(8513, "23")).await?);
            assert!(!dispatch(&config, &bot, &storage, text(8514, "переключи Торшер")).await?);
            assert_eq!(bedroom_temperature(&config).await?, Some(22.0));
            assert_eq!(
                config
                    .ha_client
                    .fetch_states_by_ids(&["light.floor_lamp".into()])
                    .await?[0]
                    .state,
                "off"
            );
            server.await??;
            open_temperature_form(&config, &storage, 8515, form).await?;
        }

        let (bot, server) =
            router::control_tests::mock_telegram_edits(vec![temperature_card_reply()]).await?;
        assert!(dispatch(&config, &bot, &storage, text(8516, "23")).await?);
        tokio::time::timeout(Duration::from_secs(5), server).await???;
        wait_for_publication(&config).await?;
        assert_eq!(bedroom_temperature(&config).await?, Some(23.0));
        config.climate_controls.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn rejected_slash_cancel_disarms_the_visible_temperature_form() -> Result<()> {
    let (config, storage, form) = temperature_menu().await?;
    open_temperature_form(&config, &storage, 8751, form.clone()).await?;
    let rejected = (
        400,
        json!({"ok":false,"error_code":400,"description":"Bad Request: can't parse entities"}),
    );
    let edit_started = Arc::new(tokio::sync::Notify::new());
    let release_edit = Arc::new(tokio::sync::Notify::new());
    let (bot, cancelled) = router::control_tests::mock_telegram_responses(
        vec![rejected.clone(), rejected],
        Some((edit_started.clone(), release_edit.clone())),
    )
    .await?;
    let cancel = dispatch(&config, &bot, &storage, text(8752, "/cancel"));
    tokio::pin!(cancel);
    tokio::select! {
        outcome = &mut cancel => anyhow::bail!("Cancel did not reach Telegram: {outcome:?}"),
        started = tokio::time::timeout(Duration::from_secs(5), edit_started.notified()) => started?,
    }
    let closed_before_reply = !config.published_form_is_current(config.root_user);
    release_edit.notify_one();
    assert!(cancel.await.is_err());

    let requests = tokio::time::timeout(Duration::from_secs(5), cancelled).await???;
    assert!(requests[0]["method"]
        .as_str()
        .unwrap()
        .to_ascii_lowercase()
        .contains("editmessage"));
    assert!(requests[1]["method"]
        .as_str()
        .unwrap()
        .to_ascii_lowercase()
        .contains("sendphoto"));
    assert_eq!(
        config
            .sessions
            .get(&config.root_user)
            .unwrap()
            .current_context,
        form.to_string()
    );

    let (bot, input) =
        router::control_tests::mock_telegram_edits(vec![temperature_card_reply()]).await?;
    let routed = dispatch(&config, &bot, &storage, text(8753, "23")).await?;
    wait_for_publication(&config).await?;
    let temperature = bedroom_temperature(&config).await?;
    input.abort();
    config.climate_controls.shutdown().await?;
    assert_eq!(
        (closed_before_reply, routed, temperature),
        (true, false, Some(22.0)),
        "a rejected redraw cannot rearm the old form",
    );
    open_temperature_form(&config, &storage, 8754, form).await?;
    Ok(())
}

#[tokio::test]
async fn rejected_slash_cancel_preserves_the_schedule_draft_for_explicit_resume() -> Result<()> {
    use crate::bot::schedule_drafts::SchedulePayload;
    use crate::db::action_groups::{ActionScheduleCommand, ActionTargetRef};

    let (config, storage, _) = temperature_menu().await?;
    let user = config.root_user;
    let group = db::action_groups::create_action_group("Evening", &config.db).await?;
    let start = Payload::Schedule(SchedulePayload::Start {
        target: ActionTargetRef::BotGroup(group),
        command: ActionScheduleCommand::TurnOn,
    });
    let (bot, publication) = router::control_tests::mock_telegram_edits(vec![
        (200, json!({"ok":true,"result":true})),
        temperature_card_reply(),
    ])
    .await?;
    assert!(dispatch(&config, &bot, &storage, callback(8761, start)).await?);
    tokio::time::timeout(Duration::from_secs(5), publication).await???;
    wait_for_publication(&config).await?;
    let dialogue = handlers::MyDialogue::new(storage.clone(), ChatId(1));
    let Some(State::ScheduleDraftTime { id, revision }) = dialogue.get().await? else {
        anyhow::bail!("Schedule time input was not opened");
    };
    let before = db::ui_drafts::load(id, user, db::schedule_drafts::KIND, &config.db)
        .await?
        .expect("existing schedule draft");
    let bad = (
        400,
        json!({"ok":false,"error_code":400,"description":"Bad Request: can't parse entities"}),
    );
    let (bot, cancelled) =
        router::control_tests::mock_telegram_edits(vec![bad.clone(), bad]).await?;
    assert!(dispatch(&config, &bot, &storage, text(8762, "/cancel"))
        .await
        .is_err());
    tokio::time::timeout(Duration::from_secs(5), cancelled).await???;
    let after = db::ui_drafts::load(id, user, db::schedule_drafts::KIND, &config.db)
        .await?
        .expect("cancelled input must retain the schedule draft");
    assert_eq!(before.status, after.status);
    assert_eq!(before.revision, after.revision);
    assert_eq!(before.payload, after.payload);
    assert!(dialogue.get().await?.is_none());

    let resume = Payload::Schedule(SchedulePayload::Time { id, revision });
    let (bot, publication) = router::control_tests::mock_telegram_edits(vec![
        (200, json!({"ok":true,"result":true})),
        temperature_card_reply(),
    ])
    .await?;
    assert!(dispatch(&config, &bot, &storage, callback(8763, resume)).await?);
    tokio::time::timeout(Duration::from_secs(5), publication).await???;
    wait_for_publication(&config).await?;
    assert!(
        matches!(dialogue.get().await?, Some(State::ScheduleDraftTime {
        id: resumed_id, revision: resumed_revision,
    }) if resumed_id == id && resumed_revision == revision)
    );
    Ok(())
}

async fn temperature_menu() -> Result<(Arc<AppConfig>, Arc<InMemStorage<State>>, Payload)> {
    use crate::bot::router::ControlPayload;

    let mut config = crate::test_support::config().await;
    let (events, _) = tokio::sync::mpsc::channel(16);
    let ha = Arc::new(crate::ha::mock::MockHa::open(config.db.clone(), events).await?);
    ha.seed_inventory().await?;
    Arc::get_mut(&mut config).unwrap().ha_client = ha;
    let user = config.root_user;
    db::add_user(user, &config.db).await?;
    let (room, device): (i64, i64) =
        sqlx::query_as("SELECT room_id, id FROM devices WHERE entity_id='climate.bedroom'")
            .fetch_one(&config.db)
            .await?;
    crate::core::update_user_state_with_mode(
        &config,
        user,
        7,
        &Payload::Control(ControlPayload::DeviceControl { room, device }).to_string(),
        UiMessageMode::Photo,
    )
    .await;
    Ok((
        config,
        InMemStorage::new(),
        Payload::TemperatureInput { room, device },
    ))
}

fn temperature_card_reply() -> (u16, Value) {
    (
        200,
        json!({"ok":true,"result":{"message_id":7,"date":1,
           "chat":{"id":1,"type":"private"},"text":"OK"}}),
    )
}

async fn open_temperature_form(
    config: &Arc<AppConfig>,
    storage: &Arc<InMemStorage<State>>,
    update: u32,
    form: Payload,
) -> Result<()> {
    let replies = vec![
        (200, json!({"ok":true,"result":true})),
        temperature_card_reply(),
    ];
    let (bot, server) = router::control_tests::mock_telegram_edits(replies).await?;
    assert!(dispatch(config, &bot, storage, callback(update, form)).await?);
    tokio::time::timeout(Duration::from_secs(5), server).await???;
    wait_for_publication(config).await?;
    assert!(config.published_form_is_current(config.root_user));
    Ok(())
}

async fn bedroom_temperature(config: &AppConfig) -> Result<Option<f32>> {
    let states = config
        .ha_client
        .fetch_states_by_ids(&["climate.bedroom".into()])
        .await?;
    Ok(states[0].attributes.temperature)
}

#[tokio::test]
async fn delayed_reviewed_confirmation_preserves_the_new_temperature_form() -> Result<()> {
    use crate::bot::router::CommandPayload;
    use crate::core::commands::{self, CommandExecution, CommandSource};
    use teloxide::types::{InlineKeyboardButtonKind, MessageId};

    for changed_scope in [false, true] {
        let (config, storage, form) = temperature_menu().await?;
        let user = config.root_user;
        sqlx::query("UPDATE devices SET critical=1 WHERE entity_id='light.floor_lamp'")
            .execute(&config.db)
            .await?;
        let CommandExecution::NeedsConfirmation { pending_id } =
            commands::execute_text(user, true, CommandSource::Text, "переключи Торшер", &config)
                .await?
        else {
            panic!("expected a persisted confirmation")
        };
        let review = Payload::Command(CommandPayload::Result { id: pending_id });
        let result_view = router::router(review.clone(), user, config.clone()).await?;
        let confirm = result_view
            .kb
            .inline_keyboard
            .iter()
            .flatten()
            .find_map(|button| {
                let InlineKeyboardButtonKind::CallbackData(data) = &button.kind else {
                    return None;
                };
                let payload = Payload::from_string(data).ok()?;
                matches!(payload, Payload::Command(CommandPayload::ConfirmReviewed { id, .. }) if id == pending_id)
                    .then_some(payload)
            })
            .expect("rendered reviewed confirmation");
        let (bot, publication) =
            router::control_tests::mock_telegram_edits(vec![temperature_card_reply()]).await?;
        super::handlers::update_view(
            &bot,
            ChatId(1),
            MessageId(7),
            user,
            result_view,
            config.clone(),
        )
        .await?;
        tokio::time::timeout(Duration::from_secs(5), publication).await???;
        assert_eq!(
            config.sessions.get(&user).unwrap().current_context,
            review.to_string()
        );

        // The confirmation key was already issued when navigation reused the message.
        open_temperature_form(&config, &storage, 8811, form.clone()).await?;
        assert_eq!(bedroom_temperature(&config).await?, Some(22.0));
        if changed_scope {
            sqlx::query("UPDATE devices SET critical=0 WHERE entity_id='light.floor_lamp'")
                .execute(&config.db)
                .await?;
        }
        for update in if changed_scope {
            vec![8812]
        } else {
            vec![8812, 8813]
        } {
            let mut replies = vec![(200, json!({"ok":true,"result":true}))];
            if !changed_scope {
                replies.push(temperature_card_reply());
            }
            let (bot, server) = router::control_tests::mock_telegram_edits(replies).await?;
            assert!(dispatch(&config, &bot, &storage, callback(update, confirm.clone())).await?);
            let requests = tokio::time::timeout(Duration::from_secs(5), server).await???;
            wait_for_publication(&config).await?;
            if !changed_scope {
                let method = requests[1]["method"].as_str().unwrap().to_ascii_lowercase();
                assert!(method.contains("sendmessage"), "{method}");
                assert!(requests[1]["text"]
                    .as_str()
                    .unwrap()
                    .contains("Команды отправлены"));
            }
            let session = config.sessions.get(&user).unwrap();
            assert_eq!(session.last_menu_id, 7);
            assert_eq!(session.current_context, form.to_string());
            drop(session);
            assert!(config.published_form_is_current(user));
        }
        assert_eq!(
            config
                .ha_client
                .fetch_states_by_ids(&["light.floor_lamp".into()])
                .await?[0]
                .state,
            if changed_scope { "off" } else { "on" },
        );

        let (bot, input) =
            router::control_tests::mock_telegram_edits(vec![temperature_card_reply()]).await?;
        assert!(dispatch(&config, &bot, &storage, text(8814, "23")).await?);
        tokio::time::timeout(Duration::from_secs(5), input).await???;
        wait_for_publication(&config).await?;
        assert_eq!(bedroom_temperature(&config).await?, Some(23.0));
        config.climate_controls.shutdown().await?;
    }
    Ok(())
}

async fn classic_cancel_card(
    config: &Arc<AppConfig>,
    choice: bool,
    paginated: bool,
) -> Result<(super::models::View, Payload, i64)> {
    use crate::bot::router::CommandPayload;
    use crate::core::commands::{
        self, ChoiceAction, ChoiceContext, CommandExecution, CommandSource,
    };

    let user = config.root_user;
    let (screen, cancel, id) = if choice {
        let context = ChoiceContext {
            action: ChoiceAction::Snapshot,
            candidates: Vec::new(),
            text: "snapshot".into(),
            source: CommandSource::Text,
            engine: "local".into(),
            back: Payload::Home,
        };
        let id = db::command_choices::create(user, &serde_json::to_string(&context)?, &config.db)
            .await?;
        (
            CommandPayload::Choice { id, page: 1 },
            CommandPayload::CancelChoice { id },
            id,
        )
    } else {
        sqlx::query("UPDATE devices SET critical=1 WHERE entity_id='light.floor_lamp'")
            .execute(&config.db)
            .await?;
        let CommandExecution::NeedsConfirmation { pending_id: id } =
            commands::execute_text(user, true, CommandSource::Text, "переключи Торшер", config)
                .await?
        else {
            panic!("expected a persisted confirmation")
        };
        (
            CommandPayload::Result { id },
            CommandPayload::Cancel { id },
            id,
        )
    };
    let mut view = router::router(Payload::Command(screen), user, config.clone()).await?;
    if paginated {
        // Keep the command route behind a real continuation page.
        view.text.push_str(&"\nRendered target".repeat(400));
        super::text_pages::prepare_classic(&mut view, user, config).await?;
        assert!(matches!(view.payload, Payload::TextPage { .. }));
    }
    let cancel = Payload::Command(cancel);
    assert!(view.kb.inline_keyboard.iter().flatten().any(|button| {
        matches!(&button.kind, teloxide::types::InlineKeyboardButtonKind::CallbackData(data)
            if *data == cancel.to_string())
    }));
    Ok((view, cancel, id))
}

async fn classic_cancel_status(config: &AppConfig, choice: bool, id: i64) -> Result<String> {
    let user = config.root_user;
    Ok(if choice {
        db::command_choices::get(id, user, &config.db)
            .await?
            .unwrap()
            .status
    } else {
        db::pending_commands::get_pending(id, user, &config.db)
            .await?
            .unwrap()
            .status
    })
}

#[tokio::test]
async fn stale_classic_cancellation_cannot_take_over_a_temperature_form() -> Result<()> {
    use tokio::sync::Notify;

    for choice in [false, true] {
        db::user::with_test_admission_capacity(8, async {
            let (config, storage, form) = temperature_menu().await?;
            let user = config.root_user;
            let (view, cancel, id) = classic_cancel_card(&config, choice, false).await?;
            crate::core::update_user_state_with_mode(
                &config,
                user,
                7,
                &view.payload.to_string(),
                UiMessageMode::Photo,
            )
            .await;

            let edit_started = Arc::new(Notify::new());
            let edit_release = Arc::new(Notify::new());
            let (publisher, edit) = router::control_tests::mock_telegram_responses(
                vec![temperature_card_reply()],
                Some((edit_started.clone(), edit_release.clone())),
            )
            .await?;
            let input_view = router::router(form.clone(), user, config.clone()).await?;
            let lock = config.ui_lock_for(user);
            let test = async {
                tokio::time::timeout(Duration::from_secs(5), edit_started.notified()).await?;
                let publication = config.view_updates.get(&user).unwrap().clone();
                let lock_owners = Arc::strong_count(&lock);
                let (bot, ack) = router::control_tests::mock_telegram_edits(vec![(
                    200,
                    json!({"ok":true,"result":true}),
                )])
                .await?;
                let wait = async {
                    tokio::time::timeout(Duration::from_secs(5), async {
                        while Arc::strong_count(&lock) <= lock_owners && !publication.is_cancelled()
                        {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await?;
                    assert!(
                        !publication.is_cancelled(),
                        "stale button replaced the publishing token"
                    );
                    edit_release.notify_one();
                    anyhow::Ok(())
                };
                let (pressed, ()) = tokio::try_join!(
                    dispatch(&config, &bot, &storage, callback(8861, cancel.clone())),
                    wait,
                )?;
                assert!(pressed);
                assert!(
                    tokio::time::timeout(Duration::from_secs(5), ack).await???[0]["method"]
                        .as_str()
                        .unwrap()
                        .to_ascii_lowercase()
                        .contains("answercallbackquery")
                );
                anyhow::Ok(())
            };
            tokio::try_join!(
                super::handlers::update_view(
                    &publisher,
                    ChatId(1),
                    teloxide::types::MessageId(7),
                    user,
                    input_view,
                    config.clone()
                ),
                test,
            )?;
            let requests = tokio::time::timeout(Duration::from_secs(5), edit).await???;
            assert!(requests[0]["method"]
                .as_str()
                .unwrap()
                .to_ascii_lowercase()
                .contains("editmessage"));
            assert!(config.published_form_is_current(user));

            let active = config.begin_view_update(user);
            let (bot, ack) = router::control_tests::mock_telegram_edits(vec![(
                200,
                json!({"ok":true,"result":true}),
            )])
            .await?;
            assert!(dispatch(&config, &bot, &storage, callback(8862, cancel)).await?);
            tokio::time::timeout(Duration::from_secs(5), ack).await???;
            assert!(!active.is_cancelled());
            config.finish_view_update(user, &active);
            tokio::time::timeout(Duration::from_secs(5), db::user::wait_admission_tasks()).await?;
            assert_eq!(classic_cancel_status(&config, choice, id).await?, "pending");
            assert!(config.published_form_is_current(user));

            let (bot, input) =
                router::control_tests::mock_telegram_edits(vec![temperature_card_reply()]).await?;
            assert!(dispatch(&config, &bot, &storage, text(8863, "23")).await?);
            tokio::time::timeout(Duration::from_secs(5), input).await???;
            assert_eq!(bedroom_temperature(&config).await?, Some(23.0));
            config.climate_controls.shutdown().await?;
            anyhow::Ok(())
        })
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn classic_cancellation_of_a_paged_card_rechecks_its_origin_after_ack() -> Result<()> {
    use tokio::sync::Notify;

    for (choice, navigate) in [(false, false), (true, false), (false, true), (true, true)] {
        db::user::with_test_admission_capacity(8, async {
            let (config, storage, form) = temperature_menu().await?;
            let user = config.root_user;
            let (view, cancel, id) = classic_cancel_card(&config, choice, true).await?;
            crate::core::update_user_state_with_mode(
                &config,
                user,
                7,
                &view.payload.to_string(),
                UiMessageMode::Text,
            )
            .await;
            let ack_started = Arc::new(Notify::new());
            let ack_release = Arc::new(Notify::new());
            let mut replies = vec![(200, json!({"ok":true,"result":true}))];
            if !navigate {
                replies.push(temperature_card_reply());
            }
            let (bot, server) = router::control_tests::mock_telegram_responses(
                replies,
                Some((ack_started.clone(), ack_release.clone())),
            )
            .await?;
            let after_ack_started = async {
                tokio::time::timeout(Duration::from_secs(5), ack_started.notified()).await?;
                assert_eq!(classic_cancel_status(&config, choice, id).await?, "pending");
                assert!(config.view_updates.contains_key(&user));
                if navigate {
                    open_temperature_form(&config, &storage, 8872, form).await?;
                }
                ack_release.notify_one();
                anyhow::Ok(())
            };
            let (pressed, ()) = tokio::try_join!(
                dispatch(&config, &bot, &storage, callback(8871, cancel)),
                after_ack_started,
            )?;
            assert!(pressed);
            tokio::time::timeout(Duration::from_secs(5), server).await???;
            tokio::time::timeout(Duration::from_secs(5), db::user::wait_admission_tasks()).await?;
            assert_eq!(
                classic_cancel_status(&config, choice, id).await?,
                if navigate { "pending" } else { "cancelled" }
            );
            if navigate {
                assert!(config.published_form_is_current(user));
            }
            config.climate_controls.shutdown().await?;
            anyhow::Ok(())
        })
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn text_cannot_execute_during_a_form_transition() -> Result<()> {
    use super::telegram_message_tests;

    let path = telegram_message_tests::temporary_database();
    let url = format!("sqlite://{}", path.display());
    let config = telegram_message_tests::runtime(&url).await?;
    let storage = InMemStorage::new();
    let user = config.root_user;
    db::add_user(user, &config.db).await?;
    crate::core::update_user_state_with_mode(
        &config,
        user,
        7,
        &Payload::Admin(AdminPayload::ListUsers).to_string(),
        UiMessageMode::Photo,
    )
    .await;
    let alias = "переключи Торшер";
    let open = callback(
        1000,
        Payload::Admin(AdminPayload::EditUserAlias { id: user }),
    );
    let ack = (200, json!({"ok":true,"result":true}));
    let card = (
        200,
        json!({"ok":true,"result":{"message_id":7,"date":1,"chat":{"id":1,"type":"private"},"text":"OK"}}),
    );
    let ack_started = Arc::new(tokio::sync::Notify::new());
    let ack_release = Arc::new(tokio::sync::Notify::new());
    let (bot, server) = router::control_tests::mock_telegram_responses(
        vec![ack.clone(), card.clone()],
        Some((ack_started.clone(), ack_release.clone())),
    )
    .await?;
    let ui_lock = config.ui_lock_for(user);
    let held = ui_lock.lock().await;
    let opening = tokio::spawn({
        let (config, bot, storage) = (config.clone(), bot.clone(), storage.clone());
        async move { dispatch(&config, &bot, &storage, open).await }
    });
    tokio::time::timeout(Duration::from_secs(5), ack_started.notified()).await?;
    assert!(!dispatch(&config, &bot, &storage, text(1001, alias)).await?);
    ack_release.notify_one();
    assert!(opening.await??);
    assert!(!dispatch(&config, &bot, &storage, text(1002, alias)).await?);
    assert_eq!(
        config
            .ha_client
            .fetch_states_by_ids(&["light.floor_lamp".into()])
            .await?[0]
            .state,
        "off"
    );
    assert_eq!(
        db::user_display::get(user, &config.db).await?.admin_alias,
        None
    );
    drop(held);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), server)
            .await???
            .len(),
        2
    );
    wait_for_publication(&config).await?;
    assert!(config.published_form_is_current(user));

    let rejected = (
        400,
        json!({"ok":false,"error_code":400,"description":"Bad Request: can't parse entities"}),
    );
    let (bot, server) = router::control_tests::mock_telegram_edits(vec![
        ack.clone(),
        rejected.clone(),
        rejected,
        card.clone(),
    ])
    .await?;
    assert!(dispatch(&config, &bot, &storage, callback(1003, Payload::Home)).await?);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), server)
            .await???
            .len(),
        4
    );
    wait_for_publication(&config).await?;
    assert!(config.published_form_is_current(user));
    assert_eq!(config.sessions.get(&user).unwrap().last_menu_id, 7);

    let (bot, server) = router::control_tests::mock_telegram_edits(vec![ack, card]).await?;
    assert!(dispatch(&config, &bot, &storage, text(1004, alias)).await?);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), server)
            .await???
            .len(),
        2
    );
    assert_eq!(
        db::user_display::get(user, &config.db)
            .await?
            .admin_alias
            .as_deref(),
        Some(alias)
    );
    assert_eq!(
        config
            .ha_client
            .fetch_states_by_ids(&["light.floor_lamp".into()])
            .await?[0]
            .state,
        "off"
    );
    config.db.close().await;
    std::fs::remove_file(path)?;
    Ok(())
}
