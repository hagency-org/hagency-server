-- That the sender of a message sent it again to an Agent: one record for
-- each message and Agent, made by the sender's client once the copy is
-- sent, and kept with the first copy it names. The server only checks that
-- the one who records it sent the message; that a copy was sent at all it
-- cannot check. The record withdraws the offer to send the message again
-- to that Agent, which only its sender is shown. No other table refers to
-- this one, and it refers to none.
--
-- Every statement here can run again on a database that already has it.
CREATE TABLE IF NOT EXISTS hagency_agent_v1.management_shared_sent_again(
 room_id text NOT NULL,
 event_id text NOT NULL,
 agent_mxid text NOT NULL,
 sender_mxid text NOT NULL,
 copy_event_id text NOT NULL,
 recorded_at_ms bigint NOT NULL,
 PRIMARY KEY(room_id,event_id,agent_mxid)
);
