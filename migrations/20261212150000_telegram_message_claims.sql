CREATE TABLE telegram_message_claims (
    chat_id INTEGER NOT NULL,
    message_id INTEGER NOT NULL,
    claimed_at INTEGER NOT NULL,
    PRIMARY KEY (chat_id, message_id)
) WITHOUT ROWID;

CREATE INDEX idx_telegram_message_claims_age ON telegram_message_claims (claimed_at);
