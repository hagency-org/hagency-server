-- A reservation is fenced for good: nothing makes a fenced intent live again,
-- and with it its assignment. A message that still waits for that assignment
-- can then never run, whatever fenced it (a replaced ledger, a cancelled
-- request, the sweep at the end of a pool's grants, or any other cause). It
-- ends at once, as a message that arrives after the fence does
-- (`assignment_authority_changed`), so that its sender reads the end instead
-- of a wait until the message's own time is over. A message that was given to
-- a process is no longer pending: its process ends it. One that waits for
-- allowance is recorded as blocked already; the chat status reads its end.
--
-- A message has one end, its first. The budget queue's end of a message is
-- now recorded on its intake as well (the server does so as it records the
-- end), and every later end changes only a message whose intake still waits,
-- so a stop, the end of its time, a fence or a replaced ledger leaves that
-- end as it is. Messages the queue ended before this migration are given the
-- same record here. The fence's rule below also passes over any message the
-- queue has ended, as an older server leaves its intake waiting. Only the
-- ends the queue writes are copied, `expired` and `head_changed`: its record
-- also allows `cancelled`, which no server writes and an intake has no reason
-- for. A message with such an end keeps its intake as it is, and the chat
-- status reads the queue's end first all the same.
--
-- The rule never stands in the way of the fence: an error in it is a
-- warning in the database server's log, with the assignment's and request's
-- ids and the error's SQLSTATE and nothing else, and the fence goes ahead.
-- The chat status reads the end from the fence itself all the same.
--
-- Work given to a process that has not begun it is given up once its
-- message's 24 hours are over (the work poll), and that end is recorded here
-- (`management_shared_work_expiries`): its message reads as expired.
--
-- And the record of a reservation's fence (migration `2026-11-28-000160`)
-- warns, as its other errors do, when it cannot read the end of the
-- reservation's time from its reserve command; it leaves that fact out, as
-- before.
--
-- Every statement here can run again on a database that already has it.
UPDATE hagency_agent_v1.management_shared_intake q
 SET state=CASE t.reason WHEN 'expired' THEN 'expired' ELSE 'blocked' END,
  reason=CASE t.reason WHEN 'expired' THEN 'event_expired' ELSE t.reason END
 FROM hagency_agent_v1.management_shared_demands d
 JOIN hagency_agent_v1.management_shared_budget_demand_terminals t ON t.demand_id=d.id
 WHERE d.intake_id=q.id AND q.state='pending' AND t.reason IN('expired','head_changed');
CREATE OR REPLACE FUNCTION hagency_agent_v1.end_waits_of_fenced_assignment() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 BEGIN
  UPDATE hagency_agent_v1.management_shared_intake q SET state='blocked',reason='assignment_authority_changed'
   WHERE q.assignment_id=NEW.id AND q.state='pending'
    AND NOT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_demands d
     JOIN hagency_agent_v1.management_shared_budget_demand_terminals t ON t.demand_id=d.id
     WHERE d.intake_id=q.id);
 EXCEPTION WHEN OTHERS THEN
  RAISE WARNING 'fenced_assignment_waits_not_ended assignment=% request=% sqlstate=%',NEW.id,NEW.request_id,SQLSTATE;
 END;
 RETURN NEW;
END;
$$;
DROP TRIGGER IF EXISTS end_waits_of_fenced_assignment ON hagency_agent_v1.management_shared_assignments;
CREATE TRIGGER end_waits_of_fenced_assignment AFTER UPDATE OF state ON hagency_agent_v1.management_shared_assignments
 FOR EACH ROW WHEN (NEW.state='fenced' AND OLD.state<>'fenced')
 EXECUTE FUNCTION hagency_agent_v1.end_waits_of_fenced_assignment();
-- The messages that already wait for a fenced assignment end the same way.
UPDATE hagency_agent_v1.management_shared_intake q SET state='blocked',reason='assignment_authority_changed'
 WHERE q.state='pending' AND q.assignment_id IN (
  SELECT id FROM hagency_agent_v1.management_shared_assignments WHERE state='fenced')
  AND NOT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_demands d
   JOIN hagency_agent_v1.management_shared_budget_demand_terminals t ON t.demand_id=d.id
   WHERE d.intake_id=q.id);
-- The end of work whose message's 24 hours ran out before its process began
-- it. It is kept as long as the work is.
CREATE TABLE IF NOT EXISTS hagency_agent_v1.management_shared_work_expiries (
 work_id text PRIMARY KEY REFERENCES hagency_agent_v1.management_shared_work(id),
 expired_at_ms bigint NOT NULL CHECK(expired_at_ms>0)
);
CREATE OR REPLACE FUNCTION hagency_agent_v1.validate_shared_work_expiry() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF NOT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_work w
   WHERE w.id=NEW.work_id AND w.state='cancelled' AND w.started_at_ms IS NULL
    AND w.created_at_ms<=NEW.expired_at_ms-86400000)
 THEN RAISE EXCEPTION 'shared_work_expiry_requires_unbegun_lapsed_work';END IF;
 RETURN NEW;
END;
$$;
DROP TRIGGER IF EXISTS validate_shared_work_expiry ON hagency_agent_v1.management_shared_work_expiries;
CREATE TRIGGER validate_shared_work_expiry BEFORE INSERT ON hagency_agent_v1.management_shared_work_expiries
 FOR EACH ROW EXECUTE FUNCTION hagency_agent_v1.validate_shared_work_expiry();
DROP TRIGGER IF EXISTS retain_shared_work_expiry ON hagency_agent_v1.management_shared_work_expiries;
CREATE TRIGGER retain_shared_work_expiry BEFORE UPDATE OR DELETE ON hagency_agent_v1.management_shared_work_expiries
 FOR EACH ROW EXECUTE FUNCTION hagency_agent_v1.retain_shared_runtime();
CREATE OR REPLACE FUNCTION hagency_agent_v1.record_agent_fence() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE at_ms bigint := (extract(epoch from clock_timestamp())*1000)::bigint;
 naming text;
 named_source text;
 reserve_ends_ms bigint;
BEGIN
 -- The record never stands in the way of the fence it records.
 BEGIN
  -- Named by this statement, and so not by a rule of the database.
  naming := current_setting('hagency.fence_source',true);
  IF pg_trigger_depth()<=1 AND split_part(naming,'@',2)=statement_timestamp()::text THEN
   named_source := split_part(naming,'@',1);
  END IF;
  -- The reserve command is the reservation's payload. One that does not
  -- read as expected leaves this fact out, not the record.
  BEGIN
   reserve_ends_ms := (NEW.payload::jsonb->>'expiresAtMs')::bigint;
  EXCEPTION WHEN OTHERS THEN
   reserve_ends_ms := NULL;
   -- Ids and the error's code only, as below.
   RAISE WARNING 'agent_fence_reserve_end_unread intent=% request=% sqlstate=%',NEW.id,NEW.request_id,SQLSTATE;
  END;
  INSERT INTO hagency_agent_v1.management_agent_fences(intent_id,fenced_at_ms,cause,facts)
  SELECT NEW.id,at_ms,
   CASE WHEN pg_trigger_depth()>1 THEN 'dependency' ELSE 'service' END,
   jsonb_strip_nulls(jsonb_build_object(
    'source',named_source,
    'requestState',r.state,
    'allocationState',a.state,
    'grantState',g.state,
    'poolGrantState',pg.state,
    'poolState',pc.state,
    'setupState',su.state,
    'planState',pl.state,
    'projectActive',pr.active,
    'roomActive',ro.active,
    'deviceRevoked',d.revoked,
    'deviceGenerationChanged',d.generation<>NEW.executor_generation,
    'sessionRevoked',s.revoked,
    'sessionEnded',s.valid_until_ms<=at_ms,
    'ownerActive',u.active,
    'startEnded',EXISTS(SELECT 1 FROM hagency_agent_v1.management_agent_runtime_commands c
      JOIN hagency_agent_v1.management_shared_assignments sa ON sa.id=c.assignment_id
      WHERE sa.request_id=NEW.request_id AND c.operation='agent.runtime.provision' AND c.expires_at_ms<=at_ms),
    'reserveEndedMsAgo',at_ms-reserve_ends_ms,
    'allocationEndedMsAgo',at_ms-a.expires_at_ms,
    'grantEndedMsAgo',at_ms-g.expires_at_ms,
    'poolGrantEndedMsAgo',at_ms-pg.expires_at_ms))::text
  FROM (SELECT 1) one
  LEFT JOIN hagency_agent_v1.management_agent_requests r ON r.id=NEW.request_id
  LEFT JOIN hagency_agent_v1.management_allocations a ON a.id=r.allocation_id
  LEFT JOIN hagency_agent_v1.management_resource_grants g ON g.id=a.grant_id
  LEFT JOIN hagency_agent_v1.management_resource_grants pg ON pg.id=r.pool_grant_id
  LEFT JOIN hagency_agent_v1.management_contributions pc ON pc.id=r.pool_contribution_id
  LEFT JOIN hagency_agent_v1.management_project_setups su ON su.id=r.setup_id
  LEFT JOIN hagency_agent_v1.management_projects pl ON pl.id=r.plan_id
  LEFT JOIN hagency_agent_v1.projects pr ON pr.id=r.domain_project_id
  LEFT JOIN hagency_agent_v1.rooms ro ON ro.room_id=r.room_id
  LEFT JOIN hagency_agent_v1.devices d ON d.id=NEW.executor_device_id AND d.user_id=NEW.executor_owner_user_id
  LEFT JOIN hagency_agent_v1.sessions s ON s.id=d.session_id
  LEFT JOIN hagency_agent_v1.users u ON u.id=NEW.executor_owner_user_id
  ON CONFLICT(intent_id) DO NOTHING;
 EXCEPTION WHEN OTHERS THEN
  -- Ids and the error's code only: an error's message can repeat values.
  RAISE WARNING 'agent_fence_record_failed intent=% request=% sqlstate=%',NEW.id,NEW.request_id,SQLSTATE;
 END;
 RETURN NEW;
END;
$$;
