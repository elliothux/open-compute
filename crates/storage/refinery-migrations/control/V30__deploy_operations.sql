-- P29.1 durable deploy operations for idempotent retry and provable-only cleanup.
CREATE TABLE deploy_operations (
  operation_id TEXT PRIMARY KEY CHECK(length(operation_id) BETWEEN 1 AND 128),
  instance_id TEXT NOT NULL CHECK(length(instance_id) = 32 AND instance_id = lower(instance_id)),
  source_url TEXT NOT NULL CHECK(length(source_url) BETWEEN 1 AND 2048),
  commit_oid TEXT NOT NULL CHECK(length(commit_oid) = 40 AND commit_oid = lower(commit_oid)),
  subdir TEXT NOT NULL DEFAULT '' CHECK(length(subdir) <= 1024),
  script_name TEXT NOT NULL CHECK(length(script_name) BETWEEN 1 AND 63),
  state TEXT NOT NULL CHECK(state IN (
    'planned', 'running', 'succeeded', 'failed', 'cleaned_up'
  )),
  created_resources_json TEXT NOT NULL DEFAULT '[]',
  version_id TEXT CHECK(version_id IS NULL OR (length(version_id) = 36 AND version_id = lower(version_id))),
  error_code TEXT CHECK(error_code IS NULL OR length(error_code) BETWEEN 1 AND 128),
  created_at_ms INTEGER NOT NULL CHECK(created_at_ms >= 0),
  updated_at_ms INTEGER NOT NULL CHECK(updated_at_ms >= 0)
) STRICT;

CREATE INDEX deploy_operations_instance_script
ON deploy_operations(instance_id, script_name, created_at_ms DESC);

CREATE INDEX deploy_operations_instance_created
ON deploy_operations(instance_id, created_at_ms DESC);
