-- A reservation is fenced for good: nothing makes a fenced intent live again,
-- and with it its assignment. A message that still waits for that assignment
-- can then never run, whatever fenced it (a replaced ledger, a cancelled
-- request, the sweep at the end of a pool's grants, or any other cause). It
-- ends at once, as a message that arrives after the fence does
-- (`assignment_authority_changed`), so that its sender reads the end instead
-- of a wait until the message's own time is over. A message that was given to
-- a process is no longer pending: its process ends it. One that waits for
-- allowance is recorded as blocked already; the chat status reads its end.
CREATE OR REPLACE FUNCTION hagency_agent_v1.end_waits_of_fenced_assignment() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 UPDATE hagency_agent_v1.management_shared_intake SET state='blocked',reason='assignment_authority_changed'
  WHERE assignment_id=NEW.id AND state='pending';
 RETURN NEW;
END;
$$;
DROP TRIGGER IF EXISTS end_waits_of_fenced_assignment ON hagency_agent_v1.management_shared_assignments;
CREATE TRIGGER end_waits_of_fenced_assignment AFTER UPDATE OF state ON hagency_agent_v1.management_shared_assignments
 FOR EACH ROW WHEN (NEW.state='fenced' AND OLD.state<>'fenced')
 EXECUTE FUNCTION hagency_agent_v1.end_waits_of_fenced_assignment();
-- The messages that already wait for a fenced assignment end the same way.
UPDATE hagency_agent_v1.management_shared_intake SET state='blocked',reason='assignment_authority_changed'
 WHERE state='pending' AND assignment_id IN (
  SELECT id FROM hagency_agent_v1.management_shared_assignments WHERE state='fenced');
