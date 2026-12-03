-- no-transaction
-- The event feed's pages (crates/kernel/src/feed.rs): built beside the outbox's writes, never holding them; alone in its
-- migration, as an index built concurrently must be.
create index concurrently if not exists outbox_feed on outbox (tenant_id, xid) where xid is not null;
