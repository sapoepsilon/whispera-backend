-- Server-side audio history (hosted STT "keep audio" and synced client
-- recordings). The audio itself lives on disk; this is the index.
CREATE TABLE recordings (
    id            TEXT PRIMARY KEY,
    account_id    TEXT NOT NULL,
    client_id     TEXT,
    created_at_ms BIGINT NOT NULL,
    stored_at     BIGINT NOT NULL,
    duration_s    DOUBLE PRECISION,
    bytes         BIGINT NOT NULL,
    content_type  TEXT NOT NULL,
    engine        TEXT NOT NULL,
    model         TEXT,
    language      TEXT,
    text          TEXT
);
CREATE UNIQUE INDEX recordings_account_client ON recordings (account_id, client_id);
CREATE INDEX recordings_account_created ON recordings (account_id, created_at_ms, id);
CREATE INDEX recordings_stored ON recordings (stored_at);
