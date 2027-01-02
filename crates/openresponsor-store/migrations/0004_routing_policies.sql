ALTER TABLE virtual_models
    ADD COLUMN constraints_json TEXT NOT NULL DEFAULT '{}';

ALTER TABLE route_targets
    ADD COLUMN constraints_json TEXT NOT NULL DEFAULT '{}';
