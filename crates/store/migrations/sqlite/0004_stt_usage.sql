-- Hosted STT passthrough: audio seconds used per account per UTC day
-- (day = unix seconds / 86400). Only durations, never audio or text.
CREATE TABLE stt_usage (
    account_id TEXT NOT NULL,
    day BIGINT NOT NULL,
    seconds BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (account_id, day)
);
