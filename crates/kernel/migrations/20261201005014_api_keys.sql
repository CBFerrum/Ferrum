-- Secret keys narrowed for servers (gapclose/design/A11-app-apis.md 2.3.3, 2.6.1; API-3b): A11 495-503 minus what
-- 20261201001003_api_key_narrowing.sql already added (apps, operations, api_key_narrowed_whole). Each new column has no
-- default or a constant one: no rewrite.
alter table api_key add column per_minute int;
alter table api_key add column per_day bigint;
alter table api_key add column api_version text not null default '2026-12-01';
-- Each check added `not valid` (no scan under the table's lock) and validated in 20261201005032 (review L13).
alter table api_key add constraint api_key_per_minute -- window: safe, an older build writes no per_minute: its rows hold null
  check (per_minute is null or per_minute between 1 and 100000) not valid;
alter table api_key add constraint api_key_per_day -- window: safe, an older build writes no per_day: its rows hold null
  check (per_day is null or per_day between 1 and 100000000) not valid;
alter table api_key add constraint api_key_api_version -- window: safe, an older build writes no api_version: its rows hold the default
  check (api_version ~ '^\d{4}-\d{2}-\d{2}$') not valid;
-- The key this one replaced (rotation keeps both until the old one's overlap ends).
alter table api_key add column rotated_from uuid;
-- Every call recorded until then (24 hours at most, API-6).
alter table api_key add column log_until timestamptz;
