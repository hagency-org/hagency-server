-- Drops the records of messages sent again. Run it only once the server
-- runs a binary from before `000166` again: such a binary neither makes nor
-- reads them, and its status offers such a message again to its sender
-- until a client of theirs reads the copy. Its up step can run again.
DROP TABLE IF EXISTS hagency_agent_v1.management_shared_sent_again;
