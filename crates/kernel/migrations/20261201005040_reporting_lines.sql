-- Reporting lines (gapclose/design/S9-sharing.md §2.3.1, slice S9-1; docs/guides/05 "Reporting lines"). Whom each person
-- reports to, the closure of those links kept by triggers, the changes waiting for a keeper, and the verbs of an own-record
-- rule that also reach the records of everyone below its holder. Additive: new columns are nullable without a default (no
-- table rewrite), the constraints on `app_user` are added `not valid` and validated in 20261201005042.

-- Whom the person reports to, as applied: changed only by `reporting::set_link` (crates/kernel/src/reporting.rs).
-- `manager_source`: `admin`, or the package whose entity declares `reporting_line` (HR: `hr`).
alter table app_user add column if not exists manager_id uuid;
alter table app_user add column if not exists manager_source text;
alter table app_user add constraint app_user_manager_source -- window: safe, an older build writes no manager column: its rows hold null
  check ((manager_source is null) or (length(manager_source) between 1 and 63)) not valid;
alter table app_user add constraint app_user_manager_not_self -- window: safe, an older build writes no manager column: its rows hold null
  check ((manager_id is null) or (manager_id <> id)) not valid;
alter table app_user add constraint app_user_manager_fk -- window: safe, an older build writes no manager column: its rows hold null
  foreign key (tenant_id, manager_id) references app_user(tenant_id, id)
  on delete set null (manager_id) deferrable initially immediate not valid;

-- Everyone above each person in the reporting line: the closure of `app_user.manager_id`, kept only by the triggers below.
create table person_below (
  tenant_id uuid not null,
  manager_id uuid not null,
  user_id uuid not null,
  depth int not null check (depth >= 1),
  primary key (tenant_id, manager_id, user_id),
  foreign key (tenant_id, manager_id) references app_user(tenant_id, id) on delete cascade deferrable initially immediate,
  foreign key (tenant_id, user_id) references app_user(tenant_id, id) on delete cascade deferrable initially immediate
);
create index person_below_user on person_below (tenant_id, user_id);

-- A manager changed: refuse a loop, then move the person and everyone below them from under their old managers to under
-- the new one. One workspace's changes wait for each other, and each statement here sees what committed before it (READ
-- COMMITTED, the kernel's level), so two changes at once cannot make a loop between them (S9 R11).
create function ferrum_manager_closure() returns trigger language plpgsql as $$
begin
  perform pg_advisory_xact_lock(hashtext('ferrum_manager'), hashtext(new.tenant_id::text));
  if new.manager_id is not null and exists (
    select 1 from person_below b where b.tenant_id = new.tenant_id and b.manager_id = new.id and b.user_id = new.manager_id
  ) then
    raise exception 'ferrum: a person cannot report to someone who reports to them' using errcode = 'P0001';
  end if;
  delete from person_below b
   where b.tenant_id = new.tenant_id
     and b.manager_id in (select a.manager_id from person_below a where a.tenant_id = new.tenant_id and a.user_id = new.id)
     and (b.user_id = new.id or b.user_id in (select d.user_id from person_below d where d.tenant_id = new.tenant_id and d.manager_id = new.id));
  if new.manager_id is not null then
    insert into person_below (tenant_id, manager_id, user_id, depth)
    select new.tenant_id, up.manager_id, down.user_id, up.depth + down.depth
      from (select new.manager_id as manager_id, 1 as depth
            union all select a.manager_id, a.depth + 1 from person_below a where a.tenant_id = new.tenant_id and a.user_id = new.manager_id) up
     cross join (select new.id as user_id, 0 as depth
            union all select d.user_id, d.depth from person_below d where d.tenant_id = new.tenant_id and d.manager_id = new.id) down;
  end if;
  return new;
end $$;
-- Standing aside while a workspace is copied (ddl::STANDS_ASIDE): moves, sandboxes and restores copy `person_below` as rows.
create trigger app_user_manager after update of manager_id on app_user
  for each row when ((old.manager_id is distinct from new.manager_id)
                     and (current_setting('ferrum.copy'::text, true) is distinct from 'on'::text))
  execute function ferrum_manager_closure();

create function ferrum_manager_closure_new() returns trigger language plpgsql as $$
begin
  perform pg_advisory_xact_lock(hashtext('ferrum_manager'), hashtext(new.tenant_id::text));
  insert into person_below (tenant_id, manager_id, user_id, depth)
  select new.tenant_id, new.manager_id, new.id, 1
  union all select new.tenant_id, a.manager_id, new.id, a.depth + 1 from person_below a where a.tenant_id = new.tenant_id and a.user_id = new.manager_id;
  return new;
end $$;
create trigger app_user_manager_new after insert on app_user
  for each row when ((new.manager_id is not null)
                     and (current_setting('ferrum.copy'::text, true) is distinct from 'on'::text))
  execute function ferrum_manager_closure_new();

-- A change of someone's manager that waits for a keeper: asked by a save of a declared reporting line that could not
-- apply it, found by the repair, or for a person who signed up after their record named a manager. One per person;
-- `requested_at` pins it: a keeper applies the row as they saw it. A person's newer ask replaces it, refused or not; the
-- repair never asks again for a manager refused. `requested_by`: the person who asked, or, for the repair, whoever last
-- changed the records that decide it (null only when the system did).
create table manager_change (
  tenant_id uuid not null,
  user_id uuid not null,
  manager_id uuid,
  source text not null check (length(source) between 1 and 63),
  state text not null default 'pending' check (state in ('pending', 'refused')),
  requested_by uuid,
  requested_agent uuid,
  requested_at timestamptz not null default clock_timestamp(),
  decided_by uuid,
  decided_at timestamptz,
  problem text check ((problem is null) or (length(problem) <= 500)),
  primary key (tenant_id, user_id),
  foreign key (tenant_id, user_id) references app_user(tenant_id, id) on delete cascade deferrable initially immediate,
  foreign key (tenant_id, manager_id) references app_user(tenant_id, id) on delete cascade deferrable initially immediate
);
create index manager_change_pending on manager_change (tenant_id, requested_at) where state = 'pending';

-- The verbs of this own-record rule that also reach the records of everyone below its holder (S9 R10). Part of the row,
-- not of its key: changing it changes this rule and nothing else. Null reads as none.
alter table role_permission add column if not exists below text[];
alter table role_permission add constraint role_permission_below -- window: safe, an older build writes no below column: its rows hold null
  check ((below is null) or (below <@ array['read', 'write', 'export']::text[])) not valid;

do $$
declare t text;
begin
  foreach t in array array['person_below', 'manager_change'] loop
    execute format('alter table %s enable row level security', t);
    execute format('alter table %s force row level security', t);
    execute format('create policy tenant_isolation on %s using (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system())) with check (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system()))', t);
  end loop;
end $$;
