-- A confirmation of one change (gapclose/design/A11-app-apis.md 2.5, 2.12, R24; API-3b): asked when the change is first
-- refused (`asked_at`), given by a step-up taken after that, and used once. One step-up confirms one change: the unique
-- index below refuses a second use of the same step-up for another change.
create table change_confirmation (
  tenant_id uuid not null references tenant(id) on delete cascade,
  user_id uuid not null,
  digest text not null check (length(digest) = 64),   -- SHA-256 (hex) of what the change is
  asked_at timestamptz not null default now(),
  step_up_at timestamptz,                              -- the step-up that confirmed it
  used_at timestamptz,
  primary key (tenant_id, user_id, digest)
);
create unique index change_confirmation_step_up on change_confirmation (tenant_id, user_id, step_up_at) where step_up_at is not null;

do $$
begin
  execute 'alter table change_confirmation enable row level security';
  execute 'alter table change_confirmation force row level security';
  execute 'create policy tenant_isolation on change_confirmation using (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system())) with check (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system()))';
end $$;
