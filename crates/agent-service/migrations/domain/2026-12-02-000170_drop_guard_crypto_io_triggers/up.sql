-- Retire the hot-path crypto_io_leases interlock triggers on core identity and
-- agent tables now that the legacy constrained agent-crypto proxy is removed.
DROP TRIGGER IF EXISTS guard_crypto_io ON hagency_agent_v1.users;
DROP TRIGGER IF EXISTS guard_crypto_io ON hagency_agent_v1.sessions;
DROP TRIGGER IF EXISTS guard_crypto_io ON hagency_agent_v1.devices;
DROP TRIGGER IF EXISTS guard_crypto_io ON hagency_agent_v1.agents;
DROP FUNCTION IF EXISTS hagency_agent_v1.guard_crypto_io();
