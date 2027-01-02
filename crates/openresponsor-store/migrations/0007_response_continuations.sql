CREATE TABLE IF NOT EXISTS response_continuations (
    id TEXT PRIMARY KEY,
    response_id TEXT NOT NULL,
    api_key_id TEXT NOT NULL REFERENCES api_keys(id) ON DELETE CASCADE,
    api_key_encrypted BLOB NOT NULL,
    status TEXT NOT NULL,
    result_response_id TEXT,
    error_code TEXT,
    error_message TEXT,
    expires_at TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    started_at TEXT,
    completed_at TEXT,
    UNIQUE(response_id, api_key_id)
);

CREATE INDEX IF NOT EXISTS idx_response_continuations_status_expiry
    ON response_continuations(status, expires_at);
CREATE INDEX IF NOT EXISTS idx_response_continuations_response_key
    ON response_continuations(response_id, api_key_id);
