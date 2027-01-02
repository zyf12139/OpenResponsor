CREATE TABLE IF NOT EXISTS registered_tools (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    description TEXT,
    parameters_json TEXT NOT NULL,
    callback_token_hash TEXT,
    enabled INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS tool_runs (
    id TEXT PRIMARY KEY,
    response_id TEXT NOT NULL,
    api_key_id TEXT NOT NULL REFERENCES api_keys(id) ON DELETE CASCADE,
    tool_id TEXT NOT NULL REFERENCES registered_tools(id) ON DELETE CASCADE,
    call_id TEXT NOT NULL,
    tool_name TEXT NOT NULL,
    arguments_json TEXT NOT NULL,
    status TEXT NOT NULL,
    output_json TEXT,
    rejection_reason TEXT,
    expires_at TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE(response_id, api_key_id, call_id)
);

CREATE INDEX IF NOT EXISTS idx_registered_tools_enabled
    ON registered_tools(enabled, name);
CREATE INDEX IF NOT EXISTS idx_tool_runs_response_key
    ON tool_runs(response_id, api_key_id);
CREATE INDEX IF NOT EXISTS idx_tool_runs_status_expiry
    ON tool_runs(status, expires_at);
