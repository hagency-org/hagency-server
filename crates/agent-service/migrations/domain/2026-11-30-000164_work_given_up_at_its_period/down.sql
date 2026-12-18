-- The rule of migration `2026-11-29-000162` is put back, under which only
-- work given up after its message's 24 hours is recorded, and the column
-- that names a record's kind is dropped. Every record is kept: one of work
-- given up at the turn of its period still reads as expired, to this
-- release and to an older one. Run this only once the server runs a binary
-- from before this migration again: this release writes the column, and a
-- step of it that gives work up fails without it. An older binary runs on a
-- database that has this migration: its records are named `day`, as they
-- are. Its up step can run again, and names `day` every record kept here.
CREATE OR REPLACE FUNCTION hagency_agent_v1.validate_shared_work_expiry() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF NOT EXISTS(SELECT 1 FROM hagency_agent_v1.management_shared_work w
   WHERE w.id=NEW.work_id AND w.state='cancelled' AND w.started_at_ms IS NULL
    AND w.created_at_ms<=NEW.expired_at_ms-86400000)
 THEN RAISE EXCEPTION 'shared_work_expiry_requires_unbegun_lapsed_work';END IF;
 RETURN NEW;
END;
$$;
ALTER TABLE hagency_agent_v1.management_shared_work_expiries
 DROP CONSTRAINT IF EXISTS management_shared_work_expiries_cause_check;
ALTER TABLE hagency_agent_v1.management_shared_work_expiries
 DROP COLUMN IF EXISTS cause;
