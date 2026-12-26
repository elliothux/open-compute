-- P29.2 durable push intents, transactional outbox events, and hashed Deploy Hooks.
CREATE TABLE artifact_push_intents (
  id TEXT PRIMARY KEY CHECK(length(id) BETWEEN 1 AND 128),
  instance_id TEXT NOT NULL CHECK(length(instance_id) = 32 AND instance_id = lower(instance_id)),
  repo_id TEXT NOT NULL REFERENCES artifact_repositories(id) ON DELETE CASCADE,
  repo_generation INTEGER NOT NULL CHECK(repo_generation >= 1),
  ref_name TEXT NOT NULL CHECK(length(ref_name) BETWEEN 1 AND 255),
  old_oid TEXT NOT NULL CHECK(length(old_oid) = 40 AND old_oid = lower(old_oid)),
  new_oid TEXT NOT NULL CHECK(length(new_oid) = 40 AND new_oid = lower(new_oid)),
  state TEXT NOT NULL CHECK(state IN ('pending', 'committed', 'paused')),
  created_at_ms INTEGER NOT NULL CHECK(created_at_ms >= 0),
  updated_at_ms INTEGER NOT NULL CHECK(updated_at_ms >= 0)
) STRICT;

CREATE INDEX artifact_push_intents_repo_ref
ON artifact_push_intents(instance_id, repo_id, ref_name, state, created_at_ms DESC);

CREATE INDEX artifact_push_intents_state
ON artifact_push_intents(instance_id, state, created_at_ms);

CREATE TABLE artifact_outbox_events (
  event_id TEXT PRIMARY KEY CHECK(length(event_id) BETWEEN 1 AND 128),
  instance_id TEXT NOT NULL CHECK(length(instance_id) = 32 AND instance_id = lower(instance_id)),
  push_intent_id TEXT NOT NULL REFERENCES artifact_push_intents(id) ON DELETE CASCADE,
  target_kind TEXT NOT NULL CHECK(target_kind IN ('build', 'queue', 'workflow')),
  target_ref TEXT NOT NULL CHECK(length(target_ref) BETWEEN 1 AND 256),
  payload_json TEXT NOT NULL,
  state TEXT NOT NULL CHECK(state IN ('pending', 'delivered', 'dead_letter')),
  attempts INTEGER NOT NULL DEFAULT 0 CHECK(attempts >= 0),
  next_retry_at_ms INTEGER NOT NULL CHECK(next_retry_at_ms >= 0),
  created_at_ms INTEGER NOT NULL CHECK(created_at_ms >= 0),
  updated_at_ms INTEGER NOT NULL CHECK(updated_at_ms >= 0),
  UNIQUE(push_intent_id, target_kind, target_ref)
) STRICT;

CREATE INDEX artifact_outbox_events_due
ON artifact_outbox_events(instance_id, state, next_retry_at_ms, created_at_ms);

CREATE INDEX artifact_outbox_events_intent
ON artifact_outbox_events(push_intent_id);

CREATE TABLE deploy_hooks (
  id TEXT PRIMARY KEY CHECK(length(id) BETWEEN 1 AND 128),
  instance_id TEXT NOT NULL CHECK(length(instance_id) = 32 AND instance_id = lower(instance_id)),
  worker_id TEXT NOT NULL REFERENCES workers(id) ON DELETE CASCADE,
  name TEXT NOT NULL CHECK(length(name) BETWEEN 1 AND 128),
  branch TEXT NOT NULL CHECK(length(branch) BETWEEN 1 AND 255),
  token_sha256 TEXT NOT NULL UNIQUE CHECK(length(token_sha256) = 64 AND token_sha256 = lower(token_sha256)),
  rate_limit_per_min INTEGER NOT NULL DEFAULT 60 CHECK(rate_limit_per_min BETWEEN 1 AND 10000),
  created_at_ms INTEGER NOT NULL CHECK(created_at_ms >= 0),
  revoked_at_ms INTEGER CHECK(revoked_at_ms IS NULL OR revoked_at_ms >= 0)
) STRICT;

CREATE INDEX deploy_hooks_worker
ON deploy_hooks(instance_id, worker_id, created_at_ms DESC);
