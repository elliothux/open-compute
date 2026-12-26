-- Store derived public resource IDs directly on resources for O(1) indexed lookups.
ALTER TABLE resources ADD COLUMN public_id TEXT;

CREATE UNIQUE INDEX resources_public_id
ON resources(kind, public_id)
WHERE public_id IS NOT NULL;
