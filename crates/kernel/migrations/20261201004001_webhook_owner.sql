-- S14-1: webhooks a person owns (gapclose/design/S14-S15-S16.md A2.1). Such a webhook is its owner's, goes with them,
-- is never an app's, and a delivery its owner may not read when it goes is `skipped`, never sent.
-- Known (S14-review M3): an older build still running beside this one fans out to a person's webhook as to a
-- workspace's (the whole record and `was`) and its sender posts that unread as the owner. A newer sender re-reads such
-- a row as the owner and sends only `thin` and `doc`, but an older one does not. So people's webhooks are made only once
-- every replica runs this build; nothing is deployed anywhere yet, and the window notes below speak of the older
-- build's own work only.
alter table webhook add column owner uuid;
alter table webhook add constraint webhook_owner_fk foreign key (tenant_id, owner) references app_user (tenant_id, id) on delete cascade
  -- window: safe for the older build's own rows, which never set an owner (see Known above)
  not valid;
alter table webhook validate constraint webhook_owner_fk;
alter table webhook add constraint webhook_one_kind check (owner is null or app is null)
  -- window: safe for the older build's own rows, which never set an owner (see Known above)
  not valid;
alter table webhook validate constraint webhook_one_kind;
alter table webhook_delivery drop constraint webhook_delivery_status_check;
alter table webhook_delivery add constraint webhook_delivery_status_check check (status in ('pending', 'delivered', 'dead', 'skipped'))
  -- window: safe, it allows what it allowed and one status more, which an older build never claims
  not valid;
alter table webhook_delivery validate constraint webhook_delivery_status_check;
