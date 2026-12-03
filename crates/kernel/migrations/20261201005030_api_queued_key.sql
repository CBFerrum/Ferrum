-- API review M2 (gapclose/reports/platform-api-review.md): work a customer queued through the customer door keeps the
-- publishable key it was asked through, so a job and an approved action are rebuilt with that key's cut (the floor, what
-- the switch leaves `public` at the time it runs, the key's apps) and refused once the key is revoked. Written by the
-- columns' defaults from the transaction's `ferrum.api_key` (crates/kernel/src/db.rs), as `audience` is. A new column
-- with no default, then the default: no rewrite.
alter table job add column api_key uuid;
alter table job alter column api_key set default nullif(current_setting('ferrum.api_key', true), '')::uuid;
alter table approval_request add column requester_key uuid;
alter table approval_request alter column requester_key set default nullif(current_setting('ferrum.api_key', true), '')::uuid;
