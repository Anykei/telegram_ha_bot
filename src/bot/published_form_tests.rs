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
            FormCase::Visible => vec![ack.clone(), good.clone(), ack, good],
            FormCase::Help => vec![ack.clone(), good.clone(), good.clone(), ack, good],
            FormCase::Superseded => vec![ack.clone(), good.clone(), ack, good],
            FormCase::Expired => vec![ack, good],
            FormCase::Rejected => vec![ack, bad.clone(), bad, good.clone(), good],
            FormCase::Pending => vec![ack, good.clone(), good],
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
                assert!(dispatch(&config, &bot, &storage, text(2, "34567")).await?);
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
                !matches!(case, FormCase::Rejected | FormCase::Pending),
                "{case:?}"
            );
            if case == FormCase::Help {
                assert!(dispatch(&config, &bot, &storage, text(2, "/help")).await?);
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
            case == FormCase::Visible,
            "{case:?}"
        );
        server.abort();
    }
    Ok(())
}
