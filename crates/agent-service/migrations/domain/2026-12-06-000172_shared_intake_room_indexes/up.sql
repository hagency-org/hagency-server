-- Index the hot room-level lookups that otherwise scan permanent-history tables.
--
-- Chat status lists a room's messages by the room named in each row's stored
-- payload: shared intake by `event_payload::jsonb->>'room_id'` and encrypted
-- candidates by `payload::jsonb->>'room_id'` (with their seven-day window).
-- The expressions below match those predicates so the planner can use them;
-- text-to-jsonb casts are immutable.
--
-- Migrations run inside one transaction, so these are plain (not CONCURRENTLY)
-- builds and hold a write lock on each table while it is indexed.
CREATE INDEX IF NOT EXISTS shared_intake_room
 ON hagency_agent_v1.management_shared_intake((event_payload::jsonb->>'room_id'));
CREATE INDEX IF NOT EXISTS shared_e2ee_candidate_room
 ON hagency_agent_v1.management_shared_e2ee_candidates((payload::jsonb->>'room_id'),received_at_ms);
