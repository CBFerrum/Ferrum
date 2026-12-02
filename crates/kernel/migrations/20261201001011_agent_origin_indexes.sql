-- no-transaction
-- An agent's queued work, by agent (the console and the stop rule read it, A2-A3 AG-6): built beside the table's writes,
-- never holding them. One statement only: PostgreSQL runs the statements of one message in one transaction, where no
-- index is built concurrently (the effects' index is the next migration). The audit trail's lines by agent wait for an
-- index the partitions take one by one.
create index concurrently if not exists job_agent on job (tenant_id, agent_id, created_at desc) where agent_id is not null;
