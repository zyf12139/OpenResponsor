ALTER TABLE route_targets
ADD COLUMN conditions_json TEXT NOT NULL DEFAULT '{}';
