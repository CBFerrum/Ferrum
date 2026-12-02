-- no-transaction
-- An agent's queued work and effects, by agent (the console and the stop rule read them, A2-A3 AG-6): built beside the
-- tables' writes, never holding them. The audit trail's lines by agent wait for an index the partitions take one by one.
create index concurrently if not exists job_agent on job (tenant_id, agent_id, created_at desc) where agent_id is not null;
create index concurrently if not exists logic_effect_agent on logic_effect (tenant_id, agent_id, created_at desc) where agent_id is not null;
