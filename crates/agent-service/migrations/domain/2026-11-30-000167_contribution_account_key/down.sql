-- The account an offer names is dropped, and an offer is no longer refused
-- for a pool of the same account open on another device. Run this only
-- once the server runs a binary from before this migration again: this
-- release writes the column. An older binary runs on a database that has
-- this migration and leaves the column empty. Its up step can run again.
DROP INDEX IF EXISTS hagency_agent_v1.management_contribution_account;
ALTER TABLE hagency_agent_v1.management_contributions
 DROP CONSTRAINT IF EXISTS management_contribution_account_key;
ALTER TABLE hagency_agent_v1.management_contributions
 DROP COLUMN IF EXISTS account_key;
