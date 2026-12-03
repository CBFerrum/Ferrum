-- no-transaction
-- A customer session's refresh family (A11 2.14.8), found when one is reused or the session ends.
create index concurrently if not exists oauth_refresh_session on oauth_refresh (tenant_id, session) where session is not null and revoked_at is null;
