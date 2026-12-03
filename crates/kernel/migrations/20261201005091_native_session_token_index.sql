-- no-transaction
-- S13-P2 review M5: one session per native access token, held by the database.
create unique index concurrently if not exists user_session_native_token on user_session (native_token) where native_token is not null -- window: safe, an older build writes no native_token
;
