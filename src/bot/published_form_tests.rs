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
