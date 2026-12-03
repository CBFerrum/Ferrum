-- An agent's approved work ended by a person (gapclose/design/A2-A3-agents.md 2.5 `end-approved-work`, C:U8, AG-10):
-- when and why; the stop rule ends every job, event, delivery and process run of the request's work, saying why.
alter table agent_request add column work_ended_at timestamptz, add column work_ended_why text;
