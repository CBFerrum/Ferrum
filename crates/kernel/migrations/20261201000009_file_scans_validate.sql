-- S7-P1: the checks 20261201000006 added `not valid`, validated here: a scan under a lock that lets reads and writes go on.
alter table file_object validate constraint file_object_scan_status_check;
alter table file_object validate constraint file_object_scan_finding_len;
