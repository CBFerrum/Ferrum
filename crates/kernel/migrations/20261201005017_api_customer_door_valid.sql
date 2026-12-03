-- 20261201005016's check on `role`, validated now that no row breaks it (A11 2.3.3).
alter table role validate constraint role_visitor_not_portal;
