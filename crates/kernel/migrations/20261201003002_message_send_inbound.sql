-- no-transaction
-- A reply is taken once (S2-P1): by its provider's id, or "sha256:" and the digest of the item when the provider gives
-- none. A STOP captured and sent again finds its row and changes nothing; a provider's retry is a repeat.
create unique index concurrently if not exists message_send_inbound on message_send (tenant_id, channel_id, provider_id) -- window: safe, an older build writes no 'in' rows
  where direction = 'in';
