-- no-transaction
-- What one sender sent in the last hour through `ferrum.message` (S2 review M1), counted without reading the workspace's log.
create index concurrently if not exists message_send_sender on message_send (tenant_id, sent_by, created_at) where sent_by is not null;
