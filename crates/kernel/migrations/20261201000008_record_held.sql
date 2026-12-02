-- S7-P2: whether a record is under a legal hold, as the guards ask it, for apps to ask in their own `where` clauses
-- (Drive's purge and pruning keep what is held) without reading `legal_hold` themselves.
create function ferrum_record_held(tenant uuid, entity text, record uuid) returns boolean language sql stable as $$
  select exists (
    select 1 from legal_hold h
    where h.tenant_id = $1 and h.released_at is null and h.entity = $2 and h.record_id = $3
  )
$$;

create or replace function ferrum_held_guard() returns trigger language plpgsql as $$
begin
  if pg_trigger_depth() = 1 and ferrum_record_held(old.tenant_id, tg_argv[0], old.id) then
    raise exception 'ferrum: this % is under a legal hold; release it first', tg_argv[0] using errcode = 'P0001';
  end if;
  return old;
end $$;

create or replace function ferrum_held_keep() returns trigger language plpgsql as $$
begin
  if ferrum_record_held(old.tenant_id, tg_argv[0], old.id) then
    insert into held_version (tenant_id, entity, record_id, row) values (old.tenant_id, tg_argv[0], old.id, to_jsonb(old));
  end if;
  return new;
end $$;
