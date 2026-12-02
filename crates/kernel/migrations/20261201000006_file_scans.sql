-- S7-P1: a stored file a rescan finds malware in is held back (`infected`) from every read until an administrator
-- deletes or releases it; when it was last scanned, and with which signature database (ClamAV's daily version).
alter table file_object drop constraint file_object_scan_status_check;
alter table file_object add constraint file_object_scan_status_check -- window: safe, it only widens: an older build writes clean or unscanned
  check (scan_status in ('clean', 'unscanned', 'infected')) not valid;
alter table file_object validate constraint file_object_scan_status_check;
alter table file_object add column scanned_at timestamptz;
alter table file_object add column scan_signatures int;
alter table file_object add column scan_finding text check (length(scan_finding) <= 200);
