-- S14-2: action tokens (gapclose/design/S14-S15-S16.md A2.2, crates/kernel/src/action_token.rs): one person's single-use
-- grant to run one capability with input fixed by the platform as it sent them a message, bound to the connection it
-- went out on and to the person's account there. Only the token's SHA-256 is kept. Gone with its person or connection.
create table action_token (
  tenant_id uuid not null references tenant(id) on delete cascade,
  id uuid not null,
  digest text not null unique,
  capability text not null,
  input jsonb not null,
  open_params text[] not null default '{}',
  for_user uuid not null,
  conn_id uuid not null,
  account text not null check (length(account) between 1 and 200),
  expires_at timestamptz not null,
  used_at timestamptz,
  created_by uuid,
  -- The call that sent it, by the automation's run and step: a retry's new token takes this one's place.
  call_key text not null,
  created_at timestamptz not null default now(),
  primary key (tenant_id, id),
  foreign key (tenant_id, for_user) references app_user (tenant_id, id) on delete cascade,
  foreign key (tenant_id, conn_id) references conn (tenant_id, id) on delete cascade
);
create index action_token_expiry on action_token (expires_at);
create index action_token_for on action_token (tenant_id, for_user);
create index action_token_conn on action_token (tenant_id, conn_id);
-- One live token per call: a call sent again makes a new one only by using up the one before it.
create unique index action_token_one_live on action_token (tenant_id, conn_id, call_key) where used_at is null;
alter table action_token enable row level security;
alter table action_token force row level security;
create policy tenant_isolation on action_token using (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system()))
  with check (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system()));
