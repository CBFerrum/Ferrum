-- Where an agent's request goes on (gapclose/design/A2-A3-agents.md 2.2 and 2.4, AG-6): work it writes or queues names the
-- agent and the run (`ferrum.agent`, `ferrum.agent_run`, written into every transaction of the request by
-- crate::db::Trace), by column default, so no writer can leave it out. A stable default is evaluated once for the rows
-- there are (none of them an agent's): no table is rewritten, and an older build's inserts take the defaults too.
alter table job add column agent_id uuid default nullif(current_setting('ferrum.agent', true), '')::uuid;
alter table job add column agent_run text default nullif(current_setting('ferrum.agent_run', true), '');
alter table outbox add column agent_id uuid default nullif(current_setting('ferrum.agent', true), '')::uuid;
alter table outbox add column agent_run text default nullif(current_setting('ferrum.agent_run', true), '');
alter table webhook_delivery add column agent_id uuid default nullif(current_setting('ferrum.agent', true), '')::uuid;
alter table webhook_delivery add column agent_run text default nullif(current_setting('ferrum.agent_run', true), '');
-- A process run carries the agent whose event started it and, only until the run next waits, the agent whose event woke
-- it; a person's event that wakes it clears the waking one (process.rs, C:U6).
alter table logic_run add column agent_id uuid default nullif(current_setting('ferrum.agent', true), '')::uuid;
alter table logic_run add column agent_run text default nullif(current_setting('ferrum.agent_run', true), '');
alter table logic_run add column woken_agent uuid;
alter table logic_run add column woken_run text;
alter table file_upload add column agent_id uuid default nullif(current_setting('ferrum.agent', true), '')::uuid;
alter table logic_effect add column agent_id uuid default nullif(current_setting('ferrum.agent', true), '')::uuid;
alter table logic_effect add column approved_by uuid;
alter table approval_request add column agent_id uuid default nullif(current_setting('ferrum.agent', true), '')::uuid;
alter table approval_request add column agent_run text default nullif(current_setting('ferrum.agent_run', true), '');
-- The agent an audit line's request was (crate::audit binds it, inside the line's hash when set). A redaction never changes it.
alter table audit_event add column agent_id uuid;
create or replace function ferrum_audit_redact_only() returns trigger language plpgsql as $$
begin
  if new.redacted is null
     or jsonb_typeof(new.redacted) <> 'array'
     or jsonb_array_length(new.redacted) <= coalesce(jsonb_array_length(old.redacted), 0)
     or (new.tenant_id, new.id, new.at, new.entity, new.record_id, new.action, new.hash)
        is distinct from (old.tenant_id, old.id, old.at, old.entity, old.record_id, old.action, old.hash)
     or new.actor is distinct from old.actor
     or new.agent_id is distinct from old.agent_id
     or new.version is distinct from old.version
     or new.request_id is distinct from old.request_id
     or new.prev_hash is distinct from old.prev_hash then
    raise exception 'audit events are append-only (only a recorded redaction may blank their values)';
  end if;
  return new;
end $$;
