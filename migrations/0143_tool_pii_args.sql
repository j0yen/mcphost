-- compat: previous -- two additive nullable columns (`tools`, `messages`) and a
-- partial index over the new `messages` column, no backfill, no table rebuild;
-- an old release never selects or writes them (PRD-mcphost-migration-safety requirement 4).
-- mcphost 0143_tool_pii_args: PRD-mcphost-pii-tagging-and-log-redaction-v2 R1.
--
-- `pii_args_json` is the JSON array of argument names a tool's publisher declared
-- as personal data (`pii: [...]` on `host.tool.publish`, or `"x-pii": true` on a
-- schema property). NULL = untagged.
ALTER TABLE tools ADD COLUMN pii_args_json TEXT;

-- `messages.dedupe_key_digest` (Sol R9-001) is the stored form of a
-- `dedupe_key` that held a tagged value: the key's digest, in a column of its
-- own. `dedupe_key` keeps every other key exactly as given, as before, so an
-- untagged key that happens to spell a digest is never read as one. NULL on
-- every row an old release writes. Unique per sender, like `dedupe_key`.
ALTER TABLE messages ADD COLUMN dedupe_key_digest TEXT;
CREATE UNIQUE INDEX IF NOT EXISTS idx_messages_dedupe_key_digest
    ON messages(from_tenant_id, dedupe_key_digest) WHERE dedupe_key_digest IS NOT NULL;
