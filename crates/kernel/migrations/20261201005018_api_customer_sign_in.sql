-- Customers signing in from someone else's frontend (gapclose/design/A11-app-apis.md 2.3.3, 2.7, 2.14.8; API-5).
-- A customer's session of a publishable key: bearer tokens only, never a cookie (S4-P4 added `host` for site sessions).
alter table user_session add column client uuid;
alter table user_session add constraint user_session_one_place -- window: safe, an older build writes no client: its rows hold null
  check (host is null or client is null) not valid;
-- Refresh tokens of one customer session form one family: a reuse ends that session alone (index: 005019).
alter table oauth_refresh add column session uuid;
-- A publishable key's customers name no agent (A3's AG-3 constraint, widened); validated in 005020.
alter table oauth_code drop constraint oauth_code_agent_named;
alter table oauth_code add constraint oauth_code_agent_named -- window: safe, widened: every row the older check let in passes
  check ((client_id like 'app:%' or client_id like 'pk\_%') = (agent_id is null)) not valid;
alter table oauth_refresh drop constraint oauth_refresh_agent_named;
alter table oauth_refresh add constraint oauth_refresh_agent_named -- window: safe, widened: every row the older check let in passes
  check ((client_id like 'app:%' or client_id like 'pk\_%') = (agent_id is null)) not valid;
