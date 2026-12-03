-- 20261201005018's checks, validated now that no row breaks them (A11 2.3.3).
alter table user_session validate constraint user_session_one_place;
alter table oauth_code validate constraint oauth_code_agent_named;
alter table oauth_refresh validate constraint oauth_refresh_agent_named;
