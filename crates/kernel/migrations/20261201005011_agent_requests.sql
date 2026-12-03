-- An agent's call that needs a person, and the money agents' calls move (gapclose/design/A2-A3-agents.md 2.2 AG-7 part,
-- 2.5, 2.7.5-2.7.6): a request is kept until a person decides it at a screen, it is cancelled or it expires; what an
-- approved run moved is counted against what was shown (`spent`), and what agents moved without a person per workspace
-- day and currency (`agent_spend`, its row locked until the adding transaction ends).
create table agent_request (
  tenant_id uuid not null references tenant(id) on delete cascade,
  id uuid not null,
  agent_id uuid not null,
  owner_id uuid not null,
  environment text not null check (length(environment) between 1 and 40),
  capability text not null check (length(capability) between 3 and 200),
  version text not null,
  capability_digest text not null,
  idempotency_key text not null check (length(idempotency_key) between 8 and 200),
  input jsonb not null,
  input_gone boolean not null default false,
  secret_params text[] not null default '{}',
  input_digest text not null,
  digest text not null,
  classes text[] not null,
  amount numeric check (amount is null or amount >= 0),
  currency text check (currency is null or currency ~ '^[A-Z]{3}$'),
  spent numeric not null default 0 check (spent >= 0),
  reason text not null check (length(reason) between 1 and 500),
  record_entity text,
  record_id uuid,
  record_digest text,
  schema_version bigint not null,
  day date not null,
  approver_role text,
  requested_by text not null,
  revision int not null,
  zone text default nullif(current_setting('ferrum.zone', true), ''),
  status text not null default 'pending' check (status in ('pending', 'done', 'rejected', 'cancelled', 'expired', 'failed')),
  created_at timestamptz not null default now(),
  expires_at timestamptz not null,
  ended_at timestamptz,
  decided_by uuid,
  on_behalf_of uuid,
  comment text check (length(comment) <= 2000),
  failure text check (length(failure) <= 2000),
  result_entity text,
  result_id uuid,
  primary key (tenant_id, id),
  unique (tenant_id, agent_id, environment, capability, idempotency_key),
  foreign key (tenant_id, agent_id, owner_id) references agent(tenant_id, id, owner_id) on delete cascade,
  check ((status = 'pending') = (ended_at is null)),
  check ((record_id is null) = (record_entity is null) and (record_id is null) = (record_digest is null))
);
-- The same call under another key while one waits is refused (C:F10 b).
create unique index agent_request_same on agent_request (tenant_id, agent_id, capability, input_digest) where status = 'pending';
create index agent_request_waiting on agent_request (tenant_id, agent_id) where status = 'pending';
create index agent_request_owner on agent_request (tenant_id, owner_id, created_at desc);
create index agent_request_due on agent_request (expires_at) where status = 'pending';
create index agent_request_kept on agent_request (ended_at) where status <> 'pending' and not input_gone;

create table agent_spend (
  tenant_id uuid not null,
  agent_id uuid not null,
  day date not null,
  currency text not null check (currency ~ '^[A-Z]{3}$'),
  amount numeric not null check (amount >= 0),
  primary key (tenant_id, agent_id, day, currency),
  foreign key (tenant_id, agent_id) references agent(tenant_id, id) on delete cascade
);

-- When approvers were last told of an agent's requests: once in ten minutes.
alter table agent add column last_notice_at timestamptz;

do $$
declare t text;
begin
  foreach t in array array['agent_request', 'agent_spend'] loop
    execute format('alter table %s enable row level security', t);
    execute format('alter table %s force row level security', t);
    execute format('create policy tenant_isolation on %s using (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system())) with check (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system()))', t);
  end loop;
end $$;
