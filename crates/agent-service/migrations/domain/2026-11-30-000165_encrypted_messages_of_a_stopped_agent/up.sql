-- An encrypted message is kept as a candidate of every verified member
-- Agent of its room, whatever that Agent's run control, as a message in the
-- clear is kept for each of them. Its candidate records the run control it
-- arrived under, as an intake row does: its revision (`control_revision`),
-- which only a stop and a later run change, and the reason that admission
-- gives a message for it (`receipt_reason`): `manual_start_required` or
-- `paused_at_receipt` while the Agent did not run, `before_running_intent`
-- when its run began after the message arrived, and none while it ran. A
-- candidate made before these columns, or by an older binary, has neither:
-- those binaries kept candidates only for an Agent that ran.
--
-- Every statement here can run again on a database that already has it.
ALTER TABLE hagency_agent_v1.management_shared_e2ee_candidates
 ADD COLUMN IF NOT EXISTS control_revision bigint;
ALTER TABLE hagency_agent_v1.management_shared_e2ee_candidates
 ADD COLUMN IF NOT EXISTS receipt_reason text;
ALTER TABLE hagency_agent_v1.management_shared_e2ee_candidates
 DROP CONSTRAINT IF EXISTS management_shared_e2ee_candidates_receipt_reason_check;
ALTER TABLE hagency_agent_v1.management_shared_e2ee_candidates
 ADD CONSTRAINT management_shared_e2ee_candidates_receipt_reason_check
 CHECK(receipt_reason IN('manual_start_required','paused_at_receipt','before_running_intent'));
