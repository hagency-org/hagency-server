CREATE INDEX shared_reply_queue_idx
    ON hagency_agent_v1.management_shared_replies (work_id)
    WHERE state IN ('pending', 'issued', 'unknown');
