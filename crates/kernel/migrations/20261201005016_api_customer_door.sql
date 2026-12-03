-- The customer door (gapclose/design/A11-app-apis.md 2.3.3, 2.6.2, 2.14.3; API-4): keys a customer-facing app embeds,
-- the handles a visitor is given, and visitor roles. New tables are made whole; `role` is small, and its check is added
-- `not valid` here and validated in 20261201005017.

-- Keys a customer-facing app embeds. Not secret: shown at any time, bound to origins and return addresses.
create table publishable_key (
  tenant_id uuid not null references tenant(id) on delete cascade,
  id uuid not null,
  key text not null unique check (key ~ '^pk_(live|test)_[a-z0-9]{24}$'),
  name text not null check (length(btrim(name)) between 1 and 100),
  origins text[] not null default '{}' check (cardinality(origins) between 0 and 20),
  -- Sign-in return addresses; on a live key https on one of its origins only (2.6.2), checked when saved.
  redirect_uris text[] not null default '{}' check (cardinality(redirect_uris) <= 10),
  apps text[] check (apps is null or cardinality(apps) between 1 and 50),
  per_minute int not null default 300 check (per_minute between 1 and 3000),
  api_version text not null default '2026-12-01' check (api_version ~ '^\d{4}-\d{2}-\d{2}$'),
  renderer_hash bytea check (renderer_hash is null or length(renderer_hash) = 32),
  renderer_old_hash bytea check (renderer_old_hash is null or length(renderer_old_hash) = 32),
  renderer_old_until timestamptz,
  trusted_networks text[] check (trusted_networks is null or cardinality(trusted_networks) <= 20),
  log_until timestamptz,
  created_by uuid,
  created_at timestamptz not null default now(),
  revoked_at timestamptz,
  revoked_by uuid,
  last_used_at timestamptz,
  primary key (tenant_id, id),
  check ((renderer_old_hash is null) = (renderer_old_until is null))
);
create unique index publishable_key_name on publishable_key (tenant_id, lower(name)) where revoked_at is null;

-- A handle: "the holder of this token may run on this record the actions it grants".
create table record_handle (
  tenant_id uuid not null references tenant(id) on delete cascade,
  digest bytea not null check (length(digest) = 32),
  entity text not null,
  record_id uuid not null,
  package text not null,
  grants text[] not null check (cardinality(grants) between 1 and 20),
  key_id uuid,
  expires_at timestamptz not null,
  revoked_at timestamptz,
  created_at timestamptz not null default now(),
  primary key (tenant_id, digest)
);
create index record_handle_record on record_handle (tenant_id, entity, record_id) where revoked_at is null;
create index record_handle_key on record_handle (tenant_id, key_id) where revoked_at is null and key_id is not null;
create index record_handle_expiry on record_handle (expires_at);

alter table role add column visitor boolean not null default false;
alter table role add constraint role_visitor_not_portal -- window: safe, an older build writes no visitor column: its rows hold the default false
  check (not (visitor and portal)) not valid;

do $$
declare t text;
begin
  foreach t in array array['publishable_key', 'record_handle'] loop
    execute format('alter table %s enable row level security', t);
    execute format('alter table %s force row level security', t);
    execute format('create policy tenant_isolation on %s using (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system())) with check (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system()))', t);
  end loop;
end $$;
