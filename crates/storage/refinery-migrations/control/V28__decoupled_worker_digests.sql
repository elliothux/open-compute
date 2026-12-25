-- Preserve original legacy worker_code_sha256 digests when converting
-- pre-decoupled versions (loader schema 1..=3) into decoupled schema 4.
CREATE TABLE version_legacy_digests (
  version_id TEXT PRIMARY KEY REFERENCES worker_versions(id) ON DELETE CASCADE,
  source_loader_schema_version INTEGER NOT NULL CHECK(source_loader_schema_version IN (1, 2, 3)),
  source_worker_code_sha256 BLOB NOT NULL CHECK(length(source_worker_code_sha256) = 32),
  converted_at_ms INTEGER NOT NULL CHECK(converted_at_ms >= 0)
) WITHOUT ROWID, STRICT;

-- Allow offline Python prepared-artifact rebuilds when the runtime pin changes
-- (producing a new prepared_identity_sha256) while keeping version authority
-- (version_id, instanceId, workerId, workerCodeSha256) strictly immutable.
DROP TRIGGER version_python_prepared_update_guard;

CREATE TRIGGER version_python_prepared_update_guard
BEFORE UPDATE ON version_python_prepared
BEGIN
  SELECT CASE WHEN NOT (
    NEW.version_id = OLD.version_id
    AND NEW.prepared_identity_sha256 != OLD.prepared_identity_sha256
    AND EXISTS (
      SELECT 1 FROM worker_versions v
      JOIN workers w ON w.id = v.worker_id
      WHERE v.id = NEW.version_id
        AND v.state IN ('validating', 'ready')
        AND v.content_kind = 'worker'
        AND substr(v.main_module, -3) = '.py'
        AND w.deleted_at_ms IS NULL
        AND json_extract(CAST(NEW.identity_json AS TEXT), '$.instanceId')
            IS json_extract(CAST(OLD.identity_json AS TEXT), '$.instanceId')
        AND json_extract(CAST(NEW.identity_json AS TEXT), '$.workerId')
            IS json_extract(CAST(OLD.identity_json AS TEXT), '$.workerId')
        AND json_extract(CAST(NEW.identity_json AS TEXT), '$.workerCodeSha256')
            IS lower(hex(v.worker_code_sha256))
    )
  ) THEN RAISE(ABORT, 'immutable Python prepared artifact') END;
END;
