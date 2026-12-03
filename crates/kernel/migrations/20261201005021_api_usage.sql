-- API-6 (gapclose/design/A11-app-apis.md 2.3.3, 2.10, 2.14.9): what each key did, per day and per app (for API access and
-- quotas); the calls a developer reads (refusals, sampled, without bodies; every call of a key while it records, its
-- secrets redacted when written); who still calls an operation on its way out. New tables: their indexes are made with them.
create table api_usage (
  tenant_id uuid not null references tenant(id) on delete cascade,
  key_id uuid not null,                        -- api_key.id or publishable_key.id
  app text not null default '',                -- the operation's app ('' for the platform's own)
  day date not null,                           -- UTC
  calls bigint not null default 0,
  refused bigint not null default 0,           -- answers 400 and above, 429s included
  limited bigint not null default 0,           -- 429s
  last_at timestamptz not null,
  primary key (tenant_id, key_id, app, day)
);
create table api_call (
  tenant_id uuid not null references tenant(id) on delete cascade,
  id bigint generated always as identity,
  at timestamptz not null default now(),
  key_id uuid not null,
  method text not null check (method in ('GET', 'POST')),
  operation text not null check (length(operation) <= 200),
  status smallint not null,
  code text check (length(code) <= 60),
  message text check (length(message) <= 500),
  ms int not null,
  request_id text not null check (length(request_id) <= 100),
  address text check (length(address) <= 64),
  customer uuid,                               -- the signed-in customer, for erasure
  input jsonb,                                 -- recording only: secret params "[redacted]", at most 16 KiB
  output jsonb,                                -- recording only: the receipt as kept (no handle, no answer-once value), at most 16 KiB
  primary key (tenant_id, id)
);
create index api_call_key on api_call (tenant_id, key_id, at desc);
create index api_call_at on api_call (at);
create index api_call_customer on api_call (tenant_id, customer) where customer is not null;
create table api_deprecated_use (
  tenant_id uuid not null references tenant(id) on delete cascade,
  key_id uuid not null,
  capability text not null,
  first_at timestamptz not null default now(),
  last_at timestamptz not null default now(),
  calls bigint not null default 1,
  told_at timestamptz,
  told_again_at timestamptz,
  primary key (tenant_id, key_id, capability)
);

do $$
declare t text;
begin
  foreach t in array array['api_usage', 'api_call', 'api_deprecated_use'] loop
    execute format('alter table %s enable row level security', t);
    execute format('alter table %s force row level security', t);
    execute format('create policy tenant_isolation on %s using (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system())) with check (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system()))', t);
  end loop;
end $$;
