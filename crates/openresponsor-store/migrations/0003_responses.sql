CREATE TABLE IF NOT EXISTS response_states (
    id TEXT NOT NULL,
    api_key_id TEXT NOT NULL REFERENCES api_keys(id) ON DELETE CASCADE,
    created_at TEXT NOT NULL,
    model TEXT NOT NULL,
    status TEXT NOT NULL,
    previous_response_id TEXT,
    conversation_id TEXT,
    output_json TEXT NOT NULL,
    messages_json TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    PRIMARY KEY (id, api_key_id)
);

CREATE INDEX IF NOT EXISTS idx_response_states_id ON response_states(id);
CREATE INDEX IF NOT EXISTS idx_response_states_key_created
    ON response_states(api_key_id, created_at);
CREATE INDEX IF NOT EXISTS idx_response_states_conversation
    ON response_states(api_key_id, conversation_id, created_at);
