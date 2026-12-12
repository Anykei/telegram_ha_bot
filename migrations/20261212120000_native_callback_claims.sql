CREATE TABLE telegram_callback_claims (
    user_id INTEGER NOT NULL,
    callback_id TEXT NOT NULL,
    claimed_at INTEGER NOT NULL,
    PRIMARY KEY (user_id, callback_id)
) WITHOUT ROWID;

CREATE INDEX idx_telegram_callback_claims_age ON telegram_callback_claims (claimed_at);
