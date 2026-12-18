-- The pools of one provider account of an owner are offered from one
-- device. A Desktop that knows the account names it on its offer
-- (`account_key`, a digest it makes for this owner), and an offer from
-- another device is refused while a pool of the same account is open on
-- the first. A row written before this migration names no account and
-- holds none.
--
-- Every statement here can run again on a database that already has it.
ALTER TABLE hagency_agent_v1.management_contributions
 ADD COLUMN IF NOT EXISTS account_key text;
ALTER TABLE hagency_agent_v1.management_contributions
 DROP CONSTRAINT IF EXISTS management_contribution_account_key;
ALTER TABLE hagency_agent_v1.management_contributions
 ADD CONSTRAINT management_contribution_account_key CHECK(account_key IS NULL OR account_key ~ '^[0-9a-f]{64}$');
CREATE INDEX IF NOT EXISTS management_contribution_account
 ON hagency_agent_v1.management_contributions(owner_user_id,account_key)
 WHERE account_key IS NOT NULL AND ledger_replaced_epoch IS NULL;
