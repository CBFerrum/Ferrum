-- When each entity's history became complete in a workspace (gapclose/design/S9-sharing.md §2.7, slice S9-3): "as of"
-- answers from `complete_from` on; `baseline_done` marks the end of the job writing one baseline event per record that
-- existed then. The trail's own indexes serve the reads (no new index on `audit_event`).
create table entity_history (
  tenant_id uuid not null references tenant(id) on delete cascade,
  entity text not null,
  complete_from timestamptz not null,
  baseline_done boolean not null default false,
  primary key (tenant_id, entity)
);

alter table entity_history enable row level security;
alter table entity_history force row level security;
create policy tenant_isolation on entity_history using (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system()))
  with check (tenant_id = (select ferrum_tenant()) or (select ferrum_is_system()));
