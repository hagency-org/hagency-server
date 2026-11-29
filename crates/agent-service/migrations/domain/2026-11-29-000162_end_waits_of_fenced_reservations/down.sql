-- A fence no longer ends the messages that wait for its assignment; a message
-- it ended stays ended. Its up step can run again.
DROP TRIGGER IF EXISTS end_waits_of_fenced_assignment ON hagency_agent_v1.management_shared_assignments;
DROP FUNCTION IF EXISTS hagency_agent_v1.end_waits_of_fenced_assignment();
