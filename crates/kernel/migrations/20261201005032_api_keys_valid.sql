-- The checks 20261201005014 added `not valid` (review L13), validated: a scan under a lock that lets reads and writes go on.
alter table api_key validate constraint api_key_per_minute;
alter table api_key validate constraint api_key_per_day;
alter table api_key validate constraint api_key_api_version;
