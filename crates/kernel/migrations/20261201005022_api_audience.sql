-- API-3a (gapclose/design/A11-app-apis.md 2.2, 2.14.1): work an outside person asked for keeps the audience it was asked
-- with, so a job and an approved action complete as the customer self, never as the member. Written by the columns'
-- defaults from the transaction's `ferrum.audience` (crates/kernel/src/db.rs), as `zone` is. A new column with no
-- default, then the default: no rewrite.
alter table job add column audience text;
alter table job alter column audience set default nullif(current_setting('ferrum.audience', true), '');
alter table approval_request add column requester_audience text;
alter table approval_request alter column requester_audience set default nullif(current_setting('ferrum.audience', true), '');
