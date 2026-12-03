-- An address that proved itself in a workspace (N9, APIQ-3 first slice): it answered a code sent to it (a code sign-in,
-- a code sign-up, a verified message code). Later mail (a journey step, a reminder) goes only where this holds.
-- A new table: nothing an older build reads.
create table proven_address (
  tenant_id uuid not null references tenant(id) on delete cascade,
  address text not null,
  proven_at timestamptz not null default now(),
  how text not null,
  primary key (tenant_id, address)
);
alter table proven_address enable row level security;
alter table proven_address force row level security;
create policy tenant_isolation on proven_address using (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system()))
  with check (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system()));
