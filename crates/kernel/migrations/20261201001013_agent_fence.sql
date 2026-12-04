-- The fence (gapclose/design/A2-A3-agents.md 2.2 and 2.4, AG-6). During an agent's call, a record, a job or an event is
-- written only by the kernel's writers, whose statements begin with the comment below, and only in the call's own
-- transaction (`ferrum.agent_tx` = the run's id, set on that transaction alone). In the agent's queued work
-- (`ferrum.agent_tx = 'queued'`) app SQL may still write records (Comms claims its mail so), but never a field that
-- decides, a money record's amount, `docstatus` or the workflow state: those only the kernel's writers change. ddl.rs
-- puts the trigger on every entity and child table beside `ferrum_held` (before insert, update or delete, for each row,
-- when the transaction carries an agent and the table does not stand aside for a copy), with the entity's name, its
-- decides fields and its money amount field from its `agent` block.
create function ferrum_agent_fence() returns trigger language plpgsql as $$
-- tg_argv: entity, decides fields (comma list; `*`: every column, a decides-everything entity's or the lines of one that
-- moves money or decides), money amount field ('' when none), the workflow's first state ('' when none)
declare
  kernel boolean := coalesce(starts_with(current_query(), '/* ferrum:write */'), false);
  o jsonb;
  n jsonb;
  f text;
begin
  if current_setting('ferrum.agent_tx', true) = 'queued' then
    if kernel then return coalesce(new, old); end if;
    if tg_argv[1] = '*' then
      raise exception using errcode = 'FA007',
        message = format('%s: an agent''s queued work changes this only through the kernel', tg_argv[0]);
    end if;
    o := to_jsonb(old);
    n := to_jsonb(new);
    -- A record queued work's SQL makes starts where the kernel starts one: the first state, a draft, nothing decided,
    -- no money (the cautious reading where the design's SQL says nothing).
    if tg_op = 'INSERT' and (coalesce(n ->> 'workflow_state', '') not in ('', tg_argv[3])
       or coalesce((n -> tg_argv[2]) not in ('null'::jsonb, '0'::jsonb), false)
       or exists (select 1 from unnest(string_to_array(tg_argv[1], ',')) d where n ->> d is not null)) then
      raise exception using errcode = 'FA007',
        message = format('%s: an agent''s queued work makes a record only as the kernel starts one', tg_argv[0]);
    end if;
    if tg_op = 'DELETE' and coalesce((o ->> 'docstatus')::int, 0) <> 0
       or tg_op = 'INSERT' and coalesce((n ->> 'docstatus')::int, 0) <> 0
       or tg_op = 'UPDATE' and (o -> 'docstatus', o -> 'workflow_state', o -> tg_argv[2])
                               is distinct from (n -> 'docstatus', n -> 'workflow_state', n -> tg_argv[2]) then
      raise exception using errcode = 'FA007',
        message = format('%s: an agent''s queued work changes this only through the kernel', tg_argv[0]);
    end if;
    foreach f in array string_to_array(tg_argv[1], ',') loop
      if tg_op <> 'DELETE' and (o -> f) is distinct from (n -> f) then
        raise exception using errcode = 'FA007',
          message = format('%s.%s: an agent''s queued work decides nothing by SQL', tg_argv[0], f);
      end if;
    end loop;
    return coalesce(new, old);
  end if;
  if not kernel then
    raise exception using errcode = 'FA001',
      message = format('%s: during an agent''s call only the kernel writes here', tg_argv[0]);
  end if;
  if coalesce(current_setting('ferrum.agent_tx', true), '') = ''
     or current_setting('ferrum.agent_tx', true) <> split_part(current_setting('ferrum.agent_run', true), ';', 1) then
    raise exception using errcode = 'FA002',
      message = format('%s: an agent''s call writes only in its own transaction', tg_argv[0]);
  end if;
  return coalesce(new, old);
end $$;
create trigger ferrum_agent_fence before insert on job for each row -- window: safe, fires only on a transaction an agent's request carries, which an older build never marks
  when (current_setting('ferrum.copy', true) is distinct from 'on' and current_setting('ferrum.agent', true) > '') execute function ferrum_agent_fence('job', '', '', '');
create trigger ferrum_agent_fence before insert on outbox for each row -- window: safe, fires only on a transaction an agent's request carries, which an older build never marks
  when (current_setting('ferrum.copy', true) is distinct from 'on' and current_setting('ferrum.agent', true) > '') execute function ferrum_agent_fence('outbox', '', '', '');
