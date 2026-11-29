-- Work given to a process that has not begun it is given up once its
-- message's 24 hours are over (`day`) or, for an Agent with periods, once
-- the period its message arrived in has turned (`period`), whichever comes
-- first, as a message that still waits ends then. Both ends are recorded
-- here, and the message reads as expired (`event_expired`) after either.
-- Migration `2026-11-29-000162` recorded the first kind only; the work poll
-- gave the second up with no record, and its message read as never started.
-- The record now names its kind (`cause`); every record made before is of
-- the first kind.
--
-- Every statement here can run again on a database that already has it.
ALTER TABLE hagency_agent_v1.management_shared_work_expiries
 ADD COLUMN IF NOT EXISTS cause text NOT NULL DEFAULT 'day';
ALTER TABLE hagency_agent_v1.management_shared_work_expiries
 DROP CONSTRAINT IF EXISTS management_shared_work_expiries_cause_check;
ALTER TABLE hagency_agent_v1.management_shared_work_expiries
 ADD CONSTRAINT management_shared_work_expiries_cause_check CHECK(cause IN('day','period'));
-- A record of either kind is of work given up never begun, made after the
-- work. One of its hours is made once they are over. The turn of a period is
-- read by the server from the reservation's calendar, so for that kind only
-- the order is checked here.
CREATE OR REPLACE FUNCTION hagency_agent_v1.validate_shared_work_expiry() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF NOT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_work w
   WHERE w.id=NEW.work_id AND w.state='cancelled' AND w.started_at_ms IS NULL
    AND w.created_at_ms<NEW.expired_at_ms
    AND (NEW.cause='period' OR w.created_at_ms<=NEW.expired_at_ms-86400000))
 THEN RAISE EXCEPTION 'shared_work_expiry_requires_unbegun_lapsed_work';END IF;
 RETURN NEW;
END;
$$;
