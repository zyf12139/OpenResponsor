CREATE TABLE IF NOT EXISTS virtual_models (
    id TEXT PRIMARY KEY NOT NULL,
    display_name TEXT,
    description TEXT,
    strategy TEXT NOT NULL DEFAULT 'failover',
    enabled INTEGER NOT NULL DEFAULT 1,
    metadata_json TEXT NOT NULL DEFAULT '{}',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS route_targets (
    id TEXT PRIMARY KEY NOT NULL,
    virtual_model_id TEXT NOT NULL REFERENCES virtual_models(id) ON DELETE CASCADE,
    model_id TEXT NOT NULL REFERENCES models(id) ON DELETE CASCADE,
    priority INTEGER NOT NULL DEFAULT 1,
    weight INTEGER NOT NULL DEFAULT 1,
    enabled INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE (virtual_model_id, model_id)
);

CREATE INDEX IF NOT EXISTS idx_route_targets_virtual ON route_targets(virtual_model_id, priority);
