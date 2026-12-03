-- Which transaction wrote each event, so a reader of the event feed pages by commit safety, as audit_event.xid does
-- (crates/kernel/src/feed.rs, gapclose/design/A4-A5-A10-mcp.md A5.8). The column is added without a default first, so
-- the table is not rewritten; rows from before keep a null xid and are never in a feed.
alter table outbox add column xid xid8;
alter table outbox alter column xid set default pg_current_xact_id();
