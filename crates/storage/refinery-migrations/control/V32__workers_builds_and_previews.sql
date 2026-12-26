-- P29.3 Workers Builds connections, lease-fenced jobs, external deliveries, preview routes, and provenance.
CREATE TABLE build_connections (
  id TEXT PRIMARY KEY CHECK(length(id) BETWEEN 1 AND 128),
  instance_id TEXT NOT NULL CHECK(length(instance_id) = 32 AND instance_id = lower(instance_id)),
  worker_id TEXT NOT NULL REFERENCES workers(id) ON DELETE CASCADE,
  repo_source_kind TEXT NOT NULL CHECK(repo_source_kind IN ('artifact', 'external')),
  repo_id TEXT REFERENCES artifact_repositories(id) ON DELETE CASCADE,
  repo_url TEXT CHECK(repo_url IS NULL OR length(repo_url) BETWEEN 1 AND 2048),
  branch TEXT NOT NULL CHECK(length(branch) BETWEEN 1 AND 255),
  subdir TEXT NOT NULL DEFAULT '' CHECK(length(subdir) <= 1024),
  build_command TEXT CHECK(build_command IS NULL OR length(build_command) <= 2048),
  root_dir TEXT NOT NULL DEFAULT '' CHECK(length(root_dir) <= 1024),
  preview_enabled INTEGER NOT NULL DEFAULT 0 CHECK(preview_enabled IN (0, 1)),
  webhook_secret_sha256 TEXT CHECK(
    webhook_secret_sha256 IS NULL
    OR (length(webhook_secret_sha256) = 64 AND webhook_secret_sha256 = lower(webhook_secret_sha256))
  ),
  created_at_ms INTEGER NOT NULL CHECK(created_at_ms >= 0),
  updated_at_ms INTEGER NOT NULL CHECK(updated_at_ms >= 0),
  CHECK(
    (repo_source_kind = 'artifact' AND repo_id IS NOT NULL)
    OR (repo_source_kind = 'external' AND repo_url IS NOT NULL)
  )
) STRICT;

CREATE INDEX build_connections_worker
ON build_connections(instance_id, worker_id, created_at_ms DESC);

CREATE INDEX build_connections_artifact_repo
ON build_connections(instance_id, repo_id)
WHERE repo_id IS NOT NULL;

CREATE INDEX build_connections_external_url
ON build_connections(instance_id, repo_url)
WHERE repo_url IS NOT NULL;

CREATE TABLE build_jobs (
  build_uuid TEXT PRIMARY KEY CHECK(length(build_uuid) BETWEEN 1 AND 128),
  instance_id TEXT NOT NULL CHECK(length(instance_id) = 32 AND instance_id = lower(instance_id)),
  connection_id TEXT REFERENCES build_connections(id) ON DELETE SET NULL,
  hook_id TEXT REFERENCES deploy_hooks(id) ON DELETE SET NULL,
  worker_id TEXT NOT NULL REFERENCES workers(id) ON DELETE CASCADE,
  trigger_kind TEXT NOT NULL CHECK(trigger_kind IN (
    'cli', 'push', 'hook', 'webhook', 'template', 'manual'
  )),
  commit_oid TEXT CHECK(
    commit_oid IS NULL OR (length(commit_oid) = 40 AND commit_oid = lower(commit_oid))
  ),
  branch TEXT NOT NULL CHECK(length(branch) BETWEEN 1 AND 255),
  status TEXT NOT NULL CHECK(status IN (
    'queued', 'initializing', 'running', 'succeeded', 'failed', 'canceled'
  )),
  lease_owner TEXT CHECK(lease_owner IS NULL OR length(lease_owner) BETWEEN 1 AND 128),
  lease_expires_at_ms INTEGER CHECK(lease_expires_at_ms IS NULL OR lease_expires_at_ms >= 0),
  version_id TEXT CHECK(
    version_id IS NULL OR (length(version_id) = 36 AND version_id = lower(version_id))
  ),
  preview_route_id TEXT CHECK(
    preview_route_id IS NULL OR length(preview_route_id) BETWEEN 1 AND 128
  ),
  log_artifact_sha256 TEXT CHECK(
    log_artifact_sha256 IS NULL
    OR (length(log_artifact_sha256) = 64 AND log_artifact_sha256 = lower(log_artifact_sha256))
  ),
  error_code TEXT CHECK(error_code IS NULL OR length(error_code) BETWEEN 1 AND 128),
  created_at_ms INTEGER NOT NULL CHECK(created_at_ms >= 0),
  updated_at_ms INTEGER NOT NULL CHECK(updated_at_ms >= 0)
) STRICT;

CREATE INDEX build_jobs_worker_created
ON build_jobs(instance_id, worker_id, created_at_ms DESC);

CREATE INDEX build_jobs_status_lease
ON build_jobs(instance_id, status, lease_expires_at_ms, created_at_ms);

CREATE UNIQUE INDEX build_jobs_active_hook
ON build_jobs(hook_id)
WHERE hook_id IS NOT NULL AND status IN ('queued', 'initializing');

CREATE TABLE build_external_deliveries (
  provider TEXT NOT NULL CHECK(provider IN ('github', 'gitlab', 'gitea', 'forgejo')),
  delivery_id TEXT NOT NULL CHECK(length(delivery_id) BETWEEN 1 AND 256),
  instance_id TEXT NOT NULL CHECK(length(instance_id) = 32 AND instance_id = lower(instance_id)),
  received_at_ms INTEGER NOT NULL CHECK(received_at_ms >= 0),
  PRIMARY KEY (provider, delivery_id)
) STRICT;

CREATE INDEX build_external_deliveries_instance_time
ON build_external_deliveries(instance_id, received_at_ms DESC);

CREATE TABLE worker_preview_routes (
  id TEXT PRIMARY KEY CHECK(length(id) BETWEEN 1 AND 128),
  instance_id TEXT NOT NULL CHECK(length(instance_id) = 32 AND instance_id = lower(instance_id)),
  worker_id TEXT NOT NULL REFERENCES workers(id) ON DELETE CASCADE,
  branch TEXT NOT NULL CHECK(length(branch) BETWEEN 1 AND 255),
  hostname TEXT NOT NULL UNIQUE CHECK(
    length(hostname) BETWEEN 1 AND 253 AND hostname = lower(hostname)
  ),
  version_id TEXT NOT NULL REFERENCES worker_versions(id) ON DELETE CASCADE,
  created_at_ms INTEGER NOT NULL CHECK(created_at_ms >= 0),
  updated_at_ms INTEGER NOT NULL CHECK(updated_at_ms >= 0),
  UNIQUE(instance_id, worker_id, branch)
) STRICT;

CREATE INDEX worker_preview_routes_worker
ON worker_preview_routes(instance_id, worker_id, created_at_ms DESC);

CREATE TABLE version_provenance (
  version_id TEXT PRIMARY KEY REFERENCES worker_versions(id) ON DELETE CASCADE,
  instance_id TEXT NOT NULL CHECK(length(instance_id) = 32 AND instance_id = lower(instance_id)),
  source_kind TEXT NOT NULL CHECK(source_kind IN (
    'cli', 'push', 'hook', 'webhook', 'template', 'manual'
  )),
  repo_url TEXT CHECK(repo_url IS NULL OR length(repo_url) BETWEEN 1 AND 2048),
  commit_oid TEXT CHECK(
    commit_oid IS NULL OR (length(commit_oid) = 40 AND commit_oid = lower(commit_oid))
  ),
  branch TEXT CHECK(branch IS NULL OR length(branch) BETWEEN 1 AND 255),
  subdir TEXT NOT NULL DEFAULT '' CHECK(length(subdir) <= 1024),
  build_uuid TEXT REFERENCES build_jobs(build_uuid) ON DELETE SET NULL,
  template_id TEXT CHECK(template_id IS NULL OR length(template_id) BETWEEN 1 AND 128),
  created_at_ms INTEGER NOT NULL CHECK(created_at_ms >= 0)
) STRICT;

CREATE INDEX version_provenance_build
ON version_provenance(instance_id, build_uuid)
WHERE build_uuid IS NOT NULL;
