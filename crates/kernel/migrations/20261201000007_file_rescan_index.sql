-- no-transaction
-- S7-P1: the rescan's work list (crate::scan), only rows that still need a look.
create index concurrently if not exists file_object_rescan on file_object (tenant_id, created_at) where scan_status <> 'infected';
