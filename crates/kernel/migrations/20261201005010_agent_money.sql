-- Money in an app's own tables (its manifest's `money_tables`; gapclose/design/A2-A3-agents.md 2.2, 2.4 row 4, AG-6 e):
-- while a transaction carries an agent, its call or its queued work alike, a row is written only inside an open money
-- frame (`ferrum.agent_frame`, set by crate::agent::frame for as long as the frame lasts), and what it moved is added to
-- that frame's rows here. ddl.rs puts the trigger on each named table once the package's SQL has made it: after insert,
-- update or delete, for each row, while `ferrum.agent` is set, with the amount column and the currency (a column; or a
-- link column and the entity it links to) as arguments.
create unlogged table agent_moved (            -- empty outside a transaction: each frame takes its own rows at its end
  tenant_id uuid not null,
  frame text not null,
  currency text not null,                      -- a code, or "<Entity>:<id>" that the frame reads as 2.7.3 reads one
  amount numeric not null check (amount >= 0)
);
create index agent_moved_frame on agent_moved (frame);
alter table agent_moved enable row level security;
alter table agent_moved force row level security;
create policy tenant_isolation on agent_moved using (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system()))
  with check (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system()));

create function ferrum_agent_money() returns trigger language plpgsql as $$
-- tg_argv: the amount column, then the currency column; or the link column and the entity it links to.
declare
  f text := coalesce(current_setting('ferrum.agent_frame', true), '');
  r jsonb := to_jsonb(coalesce(new, old));
begin
  if f = '' then
    raise exception using errcode = 'FA005',
      message = format('%s: an agent''s work moves money only inside an operation that says it does', tg_table_name);
  end if;
  insert into agent_moved values (
    (r ->> 'tenant_id')::uuid, f,
    case when tg_nargs = 2 then r ->> tg_argv[1] else tg_argv[2] || ':' || (r ->> tg_argv[1]) end,
    abs(coalesce((to_jsonb(new) ->> tg_argv[0])::numeric, 0) - coalesce((to_jsonb(old) ->> tg_argv[0])::numeric, 0)));
  return null;
end $$;
