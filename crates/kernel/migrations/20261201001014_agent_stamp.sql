-- A record an agent leaves waiting to be sent (gapclose/design/A2-A3-agents.md 2.2 and 2.4 rows 9-10, AG-6): its entity's
-- `sends` names the field and its waiting, sending, done and ended values. ddl.rs adds `agent_stamp jsonb` ({agent, run,
-- held}) to each such table with the two triggers below (arguments from `sends`). The stamp is kept whatever a statement
-- writes, whoever it acts for, and cleared only when the record reaches a done or ended value, so only the code that
-- sends the record or ends it clears it (C:U1); only the kernel's own hold and release (`ferrum.agent_hold = 'on'`)
-- change `held`, beside the app's fields (C:U5). On a stamped row the field moves only inside the stamp's run
-- (Kernel::restore_record), never while held, and from a waiting value only into a sending value; into an ended value
-- anyone may move it, nothing leaving (C:U3). Apps' selections of waiting records ask `ferrum_agent_free`.
create function ferrum_agent_stamp() returns trigger language plpgsql as $$
-- tg_argv: field, waiting values, done values, ended values (comma lists). Before insert or update.
declare
  v text := to_jsonb(new) ->> tg_argv[0];
  kept jsonb;
begin
  if tg_op = 'UPDATE' then
    kept := old.agent_stamp;
  end if;
  if v = any(string_to_array(tg_argv[2], ',')) or v = any(string_to_array(tg_argv[3], ',')) then
    new.agent_stamp := null;                     -- sent, or ended: nothing waits any more
  elsif kept is not null then
    new.agent_stamp := kept || case when current_setting('ferrum.agent_hold', true) = 'on'
                         then jsonb_build_object('held', coalesce(new.agent_stamp -> 'held', 'false'::jsonb))
                         else '{}'::jsonb end;   -- kept, whatever the statement wrote
  elsif coalesce(current_setting('ferrum.agent', true), '') <> '' and v = any(string_to_array(tg_argv[1], ',')) then
    new.agent_stamp := jsonb_build_object('agent', current_setting('ferrum.agent', true),
                                          'run', current_setting('ferrum.agent_run', true), 'held', false);
  else
    new.agent_stamp := null;                     -- not an agent's work: nothing to carry, nothing a writer can forge
  end if;
  return new;
end $$;

create function ferrum_agent_claim() returns trigger language plpgsql as $$
-- tg_argv: field, waiting values, sending values, ended values (comma lists). Before update.
declare
  was text := to_jsonb(old) ->> tg_argv[0];
  becomes text := to_jsonb(new) ->> tg_argv[0];
  run text := split_part(coalesce(current_setting('ferrum.agent_run', true), ''), ';', 1);
begin
  if old.agent_stamp is null or was is not distinct from becomes or coalesce(becomes = any(string_to_array(tg_argv[3], ',')), false) then
    return new;
  end if;
  if run is distinct from split_part(old.agent_stamp ->> 'run', ';', 1) then
    raise exception using errcode = 'FA003',
      message = format('%s %s waits for an agent''s work: it moves only inside Kernel::restore_record', tg_table_name, old.id);
  end if;
  if coalesce((old.agent_stamp ->> 'held')::boolean, false) then
    raise exception using errcode = 'FA004', message = format('%s %s is held: its agent is paused', tg_table_name, old.id);
  end if;
  if was = any(string_to_array(tg_argv[1], ',')) and not coalesce(becomes = any(string_to_array(tg_argv[2], ',')), false) then
    raise exception using errcode = 'FA006',
      message = format('%s %s: from %s it is claimed (%s) before anything else', tg_table_name, old.id, was, tg_argv[2]);
  end if;
  return new;
end $$;

-- For apps' selections of waiting records: false while the record is held (C:U5).
create function ferrum_agent_free(stamp jsonb) returns boolean language sql immutable as
  $$ select stamp is null or not coalesce((stamp ->> 'held')::boolean, false) $$;
