-- no-transaction
-- S14-1: a person's webhooks found by their owner (and a person's removal finds them) without a scan.
create index concurrently if not exists webhook_by_owner on webhook (tenant_id, owner) where owner is not null;
