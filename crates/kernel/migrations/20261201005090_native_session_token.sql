-- S13-P2 review M5: a native shell's browser session names the access token it was opened with (its SHA-256), so one
-- token opens one session, and revoking the first-party client's grant finds the sessions it opened. Null for every
-- other session; a new column an older build does not read.
alter table user_session add column native_token text;
