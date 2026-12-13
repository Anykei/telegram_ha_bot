use std::time::Duration;

use teloxide::prelude::*;
use teloxide::types::MessageId;
use tokio::sync::Semaphore;

pub const UI_PLACEHOLDER_BYTES: &[u8] = include_bytes!("assets/ha_logo.png");

static DELAYED_DELETES: DelayedDeletes = DelayedDeletes::new(4096, 4);

pub fn spawn_delayed_delete(bot: Bot, chat_id: ChatId, msg_id: MessageId, delay_secs: u64) {
    if delay_secs == 0 {
        return;
    }
    if !DELAYED_DELETES.schedule(bot, chat_id, msg_id, Duration::from_secs(delay_secs)) {
        log::warn!("operation=message_delete result=queue_full");
    }
}

struct DelayedDeletes {
    pending: Semaphore,
    in_flight: Semaphore,
}

impl DelayedDeletes {
    const fn new(max_pending: usize, max_in_flight: usize) -> Self {
        Self {
            pending: Semaphore::const_new(max_pending),
            in_flight: Semaphore::const_new(max_in_flight),
        }
    }

    fn schedule(
        &'static self,
        bot: Bot,
        chat: ChatId,
        message: MessageId,
        delay: Duration,
    ) -> bool {
        let Ok(slot) = self.pending.try_acquire() else {
            return false;
        };
        tokio::spawn(async move {
            let _slot = slot;
            tokio::time::sleep(delay).await;
            let mut result = self.delete(&bot, chat, message).await;
            if let Err(teloxide::RequestError::RetryAfter(delay)) = result {
                tokio::time::sleep(Duration::from_secs(u64::from(delay.seconds()))).await;
                result = self.delete(&bot, chat, message).await;
            }
            if result.is_err() {
                // Request errors may include a URL containing the bot token.
                log::warn!("operation=message_delete chat={chat} message={message} result=failed");
            }
        });
        true
    }

    async fn delete(
        &self,
        bot: &Bot,
        chat: ChatId,
        message: MessageId,
    ) -> Result<(), teloxide::RequestError> {
        let Ok(_request) = self.in_flight.acquire().await else {
            return Ok(());
        };
        match bot.delete_message(chat, message).await {
            Ok(_)
            | Err(teloxide::RequestError::Api(teloxide::ApiError::MessageToDeleteNotFound)) => {
                Ok(())
            }
            Err(error) => Err(error),
        }
    }
}

pub mod md {
    pub fn plain(text: &str) -> String {
        teloxide::utils::markdown::escape(text)
    }

    pub fn bold(text: &str) -> String {
        format!("*{}*", plain(text))
    }

    pub fn italic(text: &str) -> String {
        format!("_{}_", plain(text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn delayed_deletes_bound_pending_work_and_retry_after_429() -> anyhow::Result<()> {
        use serde_json::json;

        static QUEUE: DelayedDeletes = DelayedDeletes::new(2, 1);
        let success = (200, json!({"ok":true,"result":true}));
        let (bot, server) = crate::bot::router::control_tests::mock_telegram_edits(vec![
            (429, json!({"ok":false,"error_code":429,"description":"Too Many Requests","parameters":{"retry_after":1}})),
            success.clone(),
            success,
        ]).await?;
        let started = tokio::time::Instant::now();
        let delay = Duration::from_millis(50);
        assert!(QUEUE.schedule(bot.clone(), ChatId(42), MessageId(1), delay));
        assert!(QUEUE.schedule(bot.clone(), ChatId(42), MessageId(2), delay));
        assert!(!QUEUE.schedule(bot, ChatId(42), MessageId(3), delay));
        let requests = tokio::time::timeout(Duration::from_secs(5), server).await???;
        assert!(started.elapsed() >= Duration::from_secs(1));
        assert_eq!(requests[0]["message_id"], requests[2]["message_id"]);
        assert_ne!(requests[0]["message_id"], requests[1]["message_id"]);
        assert!(requests.iter().all(|request| {
            request["chat_id"] == 42
                && request["method"]
                    .as_str()
                    .unwrap()
                    .contains("DeleteMessage")
                && request["message_id"] != 3
        }));
        Ok(())
    }

    #[test]
    fn markdown_plain_escapes_v2_control_chars() {
        assert_eq!(
            md::plain("sensor.kitchen_temp (avg)_1!"),
            "sensor\\.kitchen\\_temp \\(avg\\)\\_1\\!"
        );
    }

    #[test]
    fn markdown_helpers_escape_inner_text() {
        assert_eq!(md::bold("A_B"), "*A\\_B*");
        assert_eq!(md::italic("10.5"), "_10\\.5_");
        assert_eq!(md::bold(r"A\*B\"), r"*A\\\*B\\*");
        assert_eq!(md::italic(r"A\"), r"_A\\_");
    }
}
