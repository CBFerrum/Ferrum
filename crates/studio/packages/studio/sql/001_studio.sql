-- A package ships one item of a kind and label per workspace (design S8, 2.1): two installs at once cannot write it
-- twice. No row is standard before this release, so each index covers no existing row.
create unique index if not exists studio_report_standard on e_report (tenant_id, package, label) -- window: safe, no row is standard before this release
  where is_standard;
create unique index if not exists studio_chart_standard on e_dashboard_chart (tenant_id, package, label) -- window: safe, as above
  where is_standard;
create unique index if not exists studio_card_standard on e_number_card (tenant_id, package, label) -- window: safe, as above
  where is_standard;
create unique index if not exists studio_dashboard_standard on e_dashboard (tenant_id, package, label) -- window: safe, as above
  where is_standard;
create unique index if not exists studio_space_standard on e_space (tenant_id, package, label) -- window: safe, as above
  where is_standard;
