-- Agents sign in (gapclose/design/A2-A3-agents.md, AG-3): a third-party OAuth grant always names an agent; an app's own
-- page (`app:{app}:{workspace}`) never does. Grants of third-party clients made before agents end here: the client
-- authorizes again, through the consent page, and gets an agent. Nothing is kept for them (nothing is launched).
delete from oauth_code where client_id not like 'app:%';
delete from oauth_refresh where client_id not like 'app:%';
alter table oauth_code add column agent_id uuid;
alter table oauth_code add constraint oauth_code_agent -- window: safe, an older build's codes name no agent, which the key allows
  foreign key (tenant_id, agent_id, user_id) references agent(tenant_id, id, owner_id) on delete cascade not valid;
alter table oauth_code validate constraint oauth_code_agent;
-- An older build's code for a third-party client is refused here, as this build refuses one without an agent.
alter table oauth_code add constraint oauth_code_agent_named -- window: safe, an older build's third-party grant is refused, as this build's is without an agent
  check ((client_id like 'app:%') = (agent_id is null)) not valid;
alter table oauth_code validate constraint oauth_code_agent_named;
alter table oauth_refresh add column agent_id uuid;
alter table oauth_refresh add constraint oauth_refresh_agent -- window: safe, an older build's tokens name no agent, which the key allows
  foreign key (tenant_id, agent_id, user_id) references agent(tenant_id, id, owner_id) on delete cascade not valid;
alter table oauth_refresh validate constraint oauth_refresh_agent;
alter table oauth_refresh add constraint oauth_refresh_agent_named -- window: safe, an older build's third-party grant is refused, as this build's is without an agent
  check ((client_id like 'app:%') = (agent_id is null)) not valid;
alter table oauth_refresh validate constraint oauth_refresh_agent_named;
