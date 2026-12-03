-- The claim (20261201001014) for a sender that claims and finishes in one step (N12): from a waiting value a stamped record
-- moves into a sending value, or, when its entity declares no sending value, into a done value (tg_argv[4], which ddl.rs
-- passes from DDL 6). An older build passes four arguments: tg_argv[4] is null, and the check is as it was.
create or replace function ferrum_agent_claim() returns trigger language plpgsql as $$
-- tg_argv: field, waiting values, sending values, ended values, done values (comma lists). Before update.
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
  if was = any(string_to_array(tg_argv[1], ','))
     and not coalesce(becomes = any(string_to_array(coalesce(nullif(tg_argv[2], ''), tg_argv[4]), ',')), false) then
    raise exception using errcode = 'FA006',
      message = format('%s %s: from %s it is claimed (%s) before anything else', tg_table_name, old.id, was, coalesce(nullif(tg_argv[2], ''), tg_argv[4]));
  end if;
  return new;
end $$;
