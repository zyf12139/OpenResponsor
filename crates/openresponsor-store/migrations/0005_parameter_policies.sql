ALTER TABLE virtual_models
    ADD COLUMN parameter_policy_json TEXT NOT NULL DEFAULT '{}';

ALTER TABLE api_keys
    ADD COLUMN parameter_policy_json TEXT NOT NULL DEFAULT '{}';
