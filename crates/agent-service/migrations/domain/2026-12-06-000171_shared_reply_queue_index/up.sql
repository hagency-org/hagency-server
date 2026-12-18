CREATE INDEX IF NOT EXISTS shared_reply_queue_idx
    ON hagency_agent_v1.management_shared_replies (work_id, lease_until_ms)
    WHERE state IN ('pending', 'issued', 'unknown');
