-- Sharing one record with a person or a team (gapclose/design/S9-sharing.md §2.3.1, §2.6, slice S9-2; docs/guides/05
-- "Sharing one record"). Reach for seeing and for edits only; never an entity, an action or a field group the person's
-- roles do not give; never portal people or guests (crates/kernel/src/share.rs). New table, its indexes made with it.

-- The reporting line's constraints on `app_user`, added `not valid` in 20261201005040, validated here with writes
-- carrying on.
alter table app_user validate constraint app_user_manager_source;
alter table app_user validate constraint app_user_manager_not_self;
alter table app_user validate constraint app_user_manager_fk;
alter table role_permission validate constraint role_permission_below;

create table record_share (
  tenant_id uuid not null references tenant(id) on delete cascade,
  id uuid not null,
  entity text not null,
  record_id uuid not null,
  user_id uuid,
  team_entity text,
  team_id uuid,
  access text not null check (access in ('read', 'write')),
  expires_at timestamptz,
  created_by uuid not null,
  created_at timestamptz not null default now(),
  primary key (tenant_id, id),
  check ((user_id is null) <> (team_id is null)),
  check ((team_id is null) = (team_entity is null)),
  foreign key (tenant_id, user_id) references app_user(tenant_id, id) on delete cascade deferrable initially immediate
);
create unique index record_share_user on record_share (tenant_id, entity, record_id, user_id) where user_id is not null;
create unique index record_share_team on record_share (tenant_id, entity, record_id, team_entity, team_id) where team_id is not null;
create index record_share_to_user on record_share (tenant_id, user_id, entity) include (record_id, access, expires_at, created_by, created_at) where user_id is not null;
create index record_share_to_team on record_share (tenant_id, team_entity, team_id, entity) include (record_id, access, expires_at) where team_id is not null;
create index record_share_ends on record_share (expires_at) where expires_at is not null;

alter table record_share enable row level security;
alter table record_share force row level security;
create policy tenant_isolation on record_share using (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system()))
  with check (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system()));
