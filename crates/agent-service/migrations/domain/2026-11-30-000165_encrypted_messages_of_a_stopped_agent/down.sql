-- Drops what a candidate recorded of the run control its message arrived
-- under. Run it only once the server runs a binary from before `000165`
-- again: this release writes both columns with every candidate. The
-- candidates are kept, also those of an Agent that did not run when its
-- message arrived, which an older binary never made: it reads such a one as
-- waiting, and its daemon's confirmation, once the Agent runs, admits it as
-- ended (`before_running_intent`). Its up step can run again.
ALTER TABLE hagency_agent_v1.management_shared_e2ee_candidates
 DROP CONSTRAINT IF EXISTS management_shared_e2ee_candidates_receipt_reason_check;
ALTER TABLE hagency_agent_v1.management_shared_e2ee_candidates
 DROP COLUMN IF EXISTS receipt_reason;
ALTER TABLE hagency_agent_v1.management_shared_e2ee_candidates
 DROP COLUMN IF EXISTS control_revision;
