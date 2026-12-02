-- S14-1: webhooks a person owns (gapclose/design/S14-S15-S16.md A2.1). Such a webhook is its owner's, goes with them,
-- is never an app's, and a delivery its owner may not read when it goes is `skipped`, never sent.
alter table webhook add column owner uuid;
alter table webhook add constraint webhook_owner_fk foreign key (tenant_id, owner) references app_user (tenant_id, id) on delete cascade
  -- window: safe, no row has an owner yet and an older build never sets one
  not valid;
alter table webhook validate constraint webhook_owner_fk;
alter table webhook add constraint webhook_one_kind check (owner is null or app is null)
  -- window: safe, no row has an owner yet and an older build never sets one
  not valid;
alter table webhook validate constraint webhook_one_kind;
alter table webhook_delivery drop constraint webhook_delivery_status_check;
alter table webhook_delivery add constraint webhook_delivery_status_check check (status in ('pending', 'delivered', 'dead', 'skipped'))
  -- window: safe, it allows what it allowed and one status more, which an older build never claims
  not valid;
alter table webhook_delivery validate constraint webhook_delivery_status_check;
