-- no-transaction
-- An agent's effects, by agent (A2-A3 AG-6): built beside the table's writes, never holding them; alone in its migration,
-- as an index built concurrently must be.
create index concurrently if not exists logic_effect_agent on logic_effect (tenant_id, agent_id, created_at desc) where agent_id is not null;
